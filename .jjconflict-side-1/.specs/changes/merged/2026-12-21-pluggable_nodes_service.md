# Change: Extract Nodes execution service (`kleya-noded`) and pluggable compute providers (`node-provider/v1`)

**Status:** Merged · **Merged:** 2026-12-21 · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Extract remote machine configuration (`RemoteMachine`), job execution (`RemoteJob`), PTY/pipe process and harness supervision, external terminal adapters, and streaming BLAKE3 file copy into an independent Tier 1 capability binary (`kleya-noded`), and move cloud compute provisioning out of `kleya-cli` / `kleya-aws` into out-of-process Tier 2 stdio JSON-RPC provider plugins (`node-provider/v1`, starting with `kleya-node-aws`). Drop legacy SSH provisioning, launch templates, and local SSH keypair management as part of the clean break. `kleya-noded` links zero `iroh` and zero cloud SDKs, registers ALPN `kleya/node/1` (`auth_policy = "paired-controller-only"`) with local `kleyad`, runs on compute Nodes across cloud VMs, bare-metal servers, containers, and macOS hosts, and is never installed on pure-client workstations. Spaces (`kleya-spaced`) has zero dependency on `node-core` or any compute provider plugin.

---

## Motivation

Kleya's existing remote execution engine (`copy.rs`, `process.rs`, `storage.rs`, `terminal.rs`, `codec.rs`, and operation dispatch in `daemon.rs` — over 4,000 lines of OS-level process, PTY, staging, and streaming code) and AWS EC2/SSM provisioning (`crates/kleya-aws` — ~1,260 lines pulling in `aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`, and legacy SSH template code) were compiled directly into `kleya-cli`. Expanding to heterogeneous compute Nodes (AWS EC2, Hetzner, GCP, local Docker/Tart containers, bare-metal Linux, macOS hosts) and companion capabilities such as Spaces requires decoupling execution, networking, and cloud provisioning cleanly.

Splitting Nodes into a remote execution capability binary (`kleya-noded`) over `kleyad`'s Unix-socket bus (`v1`) and out-of-process compute provider plugins (`kleya-node-<provider>` speaking `node-provider/v1` over stdio JSON-RPC) removes all cloud compute SDKs from `kleya` and `kleyad`, removes remote execution handlers from operator laptops, isolates failure domains so `kleya-noded` restarts never drop active `kleya-spaced` NFSv3 mounts, and enables first-party and third-party compute providers without recompiling `kleya`.

This spec builds on [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and [CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md), and composes optionally with [Spaces (`kleya-spaced`)](2026-12-17-kleya_space.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`01-domain-model.md`](../../01-domain-model.md) | Update `Entities`, `Relationships`, and `Required query patterns` to drop legacy SSH/template entities and point to `HostBinding` in `core/` and Node execution + compute-provider entities in `nodes/` |
| [`04-provider-port.md`](../../04-provider-port.md) | Mark `04 — Provider Port` as `Deprecated` (superseded by out-of-process `node-provider/v1` plugins in `.specs/nodes/specs/05-compute-provider-plugins.md`) |
| [`05-bootstrap-rendering.md`](../../05-bootstrap-rendering.md) | Update `Template body`, `Override semantics`, and `End-to-end flow` to remove legacy SSH templates and define generic Node install snippets + `kleya-node-aws` AL2023 bootstrap (`/opt/kleya/bin/{kleyad,kleya-noded,kleya}`, optional `kleya-enroll-aws`, optional `kleya-spaced` + `nfs-utils`) |
| [`06-launch-and-connect.md`](../../06-launch-and-connect.md) | Update `Responsibilities`, `Zero-config defaults`, `Launch ↔ connect chaining`, and `Terminate` for clean SSH-free Node launch via `node-provider/v1`, Core `kleya/core/1` enrollment, and `kleya/node/1` execution |
| [`08-testing.md`](../../08-testing.md) | Add capability-bus loopback, `node-provider/v1` fake plugin, `enroll-provider/v1`, failure-isolation, and multi-`NodeKind` readiness coverage under `Regression coverage` |
| [`12-remote-service.md`](../../12-remote-service.md) | Mark `12 — Remote service` as `Deprecated`, superseded by `.specs/core/` (`kleyad`) and `.specs/nodes/` (`kleya-noded`) |
| Adds `.specs/nodes/README.md` | Package spec index with `Read first` pointer to global `.specs/` guidelines |
| Adds `.specs/nodes/specs/00-overview.md` | Problem, goals, non-goals, crate/plugin shape, and scope summary for `kleya-noded` and `node-provider/v1` |
| Adds `.specs/nodes/specs/01-protocol-and-readiness.md` | `kleya/node/1` framing over `kleyad-streams.sock`, role tags, 4,096-entry op-ID replay ring, stream-start semantics, and pluggable Node readiness probes |
| Adds `.specs/nodes/specs/02-machine-and-jobs.md` | `RemoteMachine` `.config/` transactional staging/rollback, `RemoteJob` execution, and `TerminalAdapter` (remote and `--local-adapter`) |
| Adds `.specs/nodes/specs/03-process-io-and-terminals.md` | Pipe zstd framing, PTY raw-mode/resize lifecycle, backpressure bounds, and cooperative process-group cancellation |
| Adds `.specs/nodes/specs/04-file-copy.md` | Streaming BLAKE3 `Fetch`/`Store`, atomic `.kleya-copy-*` placement, `--force`, and prefix-verified `--resume` |
| Adds `.specs/nodes/specs/05-compute-provider-plugins.md` | Out-of-process `node-provider/v1` stdio JSON-RPC contract (`kleya-node-<provider>`) and reference `kleya-node-aws` implementation (EC2, encrypted root EBS, egress-only SG, AL2023 bootstrap, controller KMS seal) |
| Adds `.specs/nodes/specs/canonical-types.schema.json` | JSON Schema (Draft 2020-12) for `kleya/node/1` frames, readiness config, `NodeDaemonConfig`, and `node-provider/v1` compute plugin messages |

---

## Proposed changes

### `.specs/01-domain-model.md` → Entities (Modify)

Replace the `### Service entities` subsection and note retirement of legacy SSH keypair and template entities (`KeyPair`, `TemplateSpec`, `LaunchRequest`):

> ### Node entities
>
> `ProviderNode`, `NodeLaunchSpec`, `NodeProviderInfo`, `RemoteMachine`, `RemoteJob`, `RemoteArgv`, and `TerminalAdapter` belong to [`nodes`](nodes/README.md). Host identity and pairing trust live in `HostBinding` (owned by [`core`](core/README.md)). Legacy SSH `KeyPair`, `TemplateSpec`, and `LaunchRequest` entities are removed in the Nodes clean break; AWS-specific resource identifiers (`AmiId`, `SubnetId`, `SecurityGroupId`) live inside `kleya-node-aws`.

### `.specs/01-domain-model.md` → Relationships (Modify)

Replace the SSH keypair relationship diagram and `RemoteBinding` sentence with:

> Provider lookup through the selected `kleya-node-<provider>` plugin (`node-provider/v1`) remains authoritative for cloud Node selection. A private local `HostBinding` indexed by provider, scope, and immutable host ID (see [`core/specs/01-identity-and-enrollment.md`](core/specs/01-identity-and-enrollment.md)) supplies post-quantum trust state only. Bare-metal, macOS, and container Nodes enroll directly into `HostBinding` via `--fingerprint` without a cloud compute provider plugin.

### `.specs/01-domain-model.md` → Required query patterns (Modify)

Replace the SSH keypair/template rows with `node-provider/v1` plugin queries (`List`, `Describe`, `FindByNonce`, `Terminate`) documented in [`nodes/specs/05-compute-provider-plugins.md`](../../nodes/specs/05-compute-provider-plugins.md).

### `.specs/04-provider-port.md` → 04 — Provider Port (Modify)

Replace the status header and opening paragraph with a deprecation notice pointing to [`nodes/specs/05-compute-provider-plugins.md`](../../nodes/specs/05-compute-provider-plugins.md):

> **Status:** Deprecated · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** Repo-wide
>
> The in-process `CloudCompute` and `KeyStore` traits and monolithic `kleya-aws` adapter are superseded by the out-of-process `node-provider/v1` stdio JSON-RPC plugin contract and reference `kleya-node-aws` binary in [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md). Legacy SSH keypair and launch-template ports are removed. Retained for historical reference only.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Replace the SSH forwarding, rsync, and service-install paragraphs (`With forwarding support enabled...` through `...installs a verified executable.`):

> Bootstrap rendering is owned by each compute provider plugin (for AWS EC2, `kleya-node-aws` rendering Amazon Linux 2023 user data) embedding a shared Node installation snippet from `kleya-bootstrap-assets`. The Node install step creates `/opt/kleya/bin` owned by the development user (`ec2-user` on AL2023), installs the verified `kleyad`, `kleya-noded`, and `kleya` binaries there (plus `kleya-enroll-aws` when `--enrollment secret` is selected, and `kleya-spaced` + `nfs-utils` when Spaces is enabled), links `/usr/local/bin/kleya` to `/opt/kleya/bin/kleya`, writes `/usr/local/libexec/kleyad-restore` and `/usr/local/libexec/kleyad-unconfirmed`, and enables two independent systemd units: `kleyad.service` (`ExecStart=/opt/kleya/bin/kleyad serve`) and `kleya-noded.service` (`ExecStart=/opt/kleya/bin/kleya-noded serve`), plus `kleya-spaced@.service` template support when Spaces is enabled. Neither restore hook runs as root. **Ownership.** Keeping `/opt/kleya/bin` writable by `ec2-user` introduces no new privilege boundary only because `ec2-user` has passwordless `sudo` on AL2023 boxes; if passwordless `sudo` is ever removed, installation must move to a root-owned verified installer helper.

### `.specs/05-bootstrap-rendering.md` → Override semantics (Modify)

Replace the legacy template override and service-launch paragraphs:

> Legacy SSH template rendering and passthrough overrides are removed. For cloud Node launches, the active `kleya-node-<provider>` plugin renders per-instance bootstrap user data retaining the 16 KiB gzip wire cap (`USER_DATA_GZIP_BYTES_MAX`) where applicable. Pass only public inputs: controller public `EndpointId`, enrollment mode, public delivery key identifier (for `secret` mode), enabled capability list, and unique public launch nonce. `kleya-node-aws` installs the matching Linux binaries (`kleyad`, `kleya-noded`, `kleya`, optional `kleya-enroll-aws`, optional `kleya-spaced`) from pinned `https://` or `s3://` URLs (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against pinned digests (all post-boot updates and `kleya cap` installs verify `blake3.sum` via `kleyad`), masks OpenSSH daemon/socket units, and enables `kleyad.service` and `kleya-noded.service` without blocking `cloud-final`. Fail closed on missing artifacts or failed verification. Never embed machine files, job contents, grants, or private keys.

### `.specs/05-bootstrap-rendering.md` → End-to-end flow (Modify)

Update the flow note to state that `kleya-node-aws` invokes the bootstrap renderer and encoder directly inside `Launch` (`node-provider/v1`) and submits the resulting base64 user data to EC2 `RunInstances` without creating launch templates.

### `.specs/06-launch-and-connect.md` → Responsibilities (Modify)

Replace the SSH-and-service split with the single Nodes launch and connect responsibility set:

> Legacy SSH launch, `KeyStore` reconciliation, TCP-22 probing, SSH cloud-init waiting, and `execvp ssh` are removed. `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`) to create a cloud Node, waits for `Running` against a cancellable `Deadline`, enrolls over `kleya/core/1` via local `kleyad`, attaches any requested Space, applies `RemoteMachine`, runs `RemoteJob`, and opens a `kleya/node/1` interactive shell when `--connect` is passed. `kleya connect` opens a `kleya/node/1` PTY login shell directly via `kleyad`.

### `.specs/06-launch-and-connect.md` → Zero-config defaults (Modify)

Replace the legacy SSH defaults table with a note that provider-specific compute defaults (`region`, `instance_type`, `market`, `ami_alias`) belong to each `kleya-node-<provider>` plugin (`[providers.<name>]`), while `kleya` enforces shared wait budgets (`LAUNCH_WAIT_SECONDS_MAX = 600 s`, readiness budget `900 s`).

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Replace the service-readiness paragraph and drop the `launch --ssh` table:

> Machine settings, jobs, `--space`, `--wait-bootstrap`, and `--connect` on a Node launch require authenticated Core enrollment over `kleya/core/1` and positive readiness reported by `kleya-noded` over `kleya/node/1`. Reject `--no-wait-bootstrap` with these options. Wait up to 900 seconds after `Running` for Core enrollment and Node readiness, then attach any requested Space via `kleyad`, apply `RemoteMachine`, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages. Stopping on failure or cancellation leaves the Node running and preserves confirmed settings.

### `.specs/06-launch-and-connect.md` → Terminate (Modify)

Update termination flow to dispatch `Terminate` through the active `kleya-node-<provider>` plugin (`node-provider/v1`) after releasing any active local Space leases on the target Node, removing `HostBinding` only after authoritative termination confirmation.

### `.specs/08-testing.md` → Regression coverage (Add)

Append:

> - Exercise `kleya-noded` end-to-end over a real loopback `kleyad` capability bus (`kleyad.sock` + `kleyad-streams.sock`), verifying `paired-controller-only` enforcement, 4,096-entry op-ID replay rejection, stream-arrival start semantics, zstd pipe flushing, PTY resize/cleanup, and resumable BLAKE3 file copy.
> - Exercise `node-provider/v1` stdio JSON-RPC dispatch against a deterministic fake `kleya-node-fake` plugin binary (covering `DescribeProvider`, `Launch`, `WaitRunning`, `List`, `Describe`, `Terminate`, `FindByNonce`, `EnrollmentPreflight`, `EnrollmentSeal`, SIGINT `Cancel`, oversized-frame rejection, and untrusted-permission plugin refusal) plus Floci integration tests inside `kleya-node-aws` (verifying encrypted root EBS mappings and zero-ingress security group).
> - Exercise `enroll-provider/v1` (`kleya-enroll-aws`) with mock IMDSv2/KMS fixtures confirming zero cloud SDKs in `kleyad` and rejection of mismatched instance IDs or KMS key IDs.
> - Verify failure-domain isolation: killing or restarting `kleya-noded` leaves `kleyad` and active `kleya-spaced` mounts operational, and `kleya-noded` re-registers `kleya/node/1` automatically upon restart.
> - Exercise `NodeReadinessProbe` across `cloud-init`, `immediate` (bare-metal/macOS/container), and failing custom probe configurations.

### `.specs/12-remote-service.md` → 12 — Remote service (Modify)

Replace the status header and opening paragraph with a deprecation notice pointing to [`core/README.md`](../../core/README.md) and [`nodes/README.md`](../../nodes/README.md):

> **Status:** Deprecated · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** Repo-wide
>
> This monolithic single-binary service specification is superseded by [`core/README.md`](core/README.md) (`kleyad` networking, post-quantum `kleya/core/1` enrollment, ALPN capability bus, and updates) and [`nodes/README.md`](nodes/README.md) (`kleya-noded` machine settings, jobs, process I/O, terminals, file copy, and `node-provider/v1` compute plugins). Retained for historical reference only.

### `.specs/nodes/README.md` (Add)

> # Kleya Nodes (`kleya-noded` and `node-provider/v1`) specifications
>
> **Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding discipline in [`../development-guidelines.md`](../development-guidelines.md), Core capability bus rules in [`../core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md), and CLI syntax in [`../cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) apply across `kleya-noded` and `kleya-node-<provider>` plugins.
>
> | Page | Topic |
> |---|---|
> | [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, crate/plugin shape, and scope summary |
> | [`specs/01-protocol-and-readiness.md`](specs/01-protocol-and-readiness.md) | `kleya/node/1` protocol over `kleyad` streams, role tags, replay protection, and Node readiness probes |
> | [`specs/02-machine-and-jobs.md`](specs/02-machine-and-jobs.md) | `RemoteMachine` `.config/` management, `RemoteJob` execution, and remote/local `TerminalAdapter` |
> | [`specs/03-process-io-and-terminals.md`](specs/03-process-io-and-terminals.md) | Pipe zstd framing, PTY handling, backpressure bounds, and process-group cancellation |
> | [`specs/04-file-copy.md`](specs/04-file-copy.md) | Streaming BLAKE3 `Fetch`/`Store`, atomic staging, `--force`, and prefix-verified `--resume` |
> | [`specs/05-compute-provider-plugins.md`](specs/05-compute-provider-plugins.md) | Out-of-process `node-provider/v1` stdio JSON-RPC plugin contract and reference `kleya-node-aws` binary |
> | [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for `kleya/node/1` frames, readiness config, `NodeDaemonConfig`, and `node-provider/v1` messages |

### `.specs/nodes/specs/00-overview.md` (Add)

> # Nodes (`kleya-noded` and `node-provider/v1`) — Design Overview
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> **Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md).
>
> The Nodes capability spans two cleanly separated roles backed by shared `node-core` types:
>
> 1. **`kleya-noded`** — the remote compute-execution Tier 1 capability daemon running on compute Nodes (EC2 instances, Hetzner/GCP VMs, bare-metal Linux servers, containers, and enrolled macOS hosts). It applies `RemoteMachine` settings, runs `RemoteJob` documents, supervises coding harnesses over pipes or PTYs, launches external terminal sessions, and transfers regular files with BLAKE3 verification over streams bridged from local `kleyad` on ALPN `kleya/node/1`.
> 2. **`kleya-node-<provider>`** — out-of-process Tier 2 compute provider plugins (starting with `kleya-node-aws`) speaking line-delimited stdio JSON-RPC (`node-provider/v1`) to `kleya` on the operator workstation for `launch`, `list`, `describe`, `wait-running`, `terminate`, and optional controller-side secret enrollment sealing.
>
> ---
>
> ## Goals
>
> 1. Decouple `kleya-noded` completely from `iroh`, NAT traversal, and cloud provider SDKs by consuming `kleyad`'s `0600` Unix-socket capability bus (`v1`).
> 2. Isolate every cloud compute SDK (`aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`, future Hetzner/GCP/Docker SDKs) inside standalone `kleya-node-<provider>` stdio JSON-RPC plugins invisible to `kleyad`, `kleya-noded`, and `kleya-spaced`.
> 3. Preserve 100% of Kleya's execution guarantees: atomic `.config/` rollback, BLAKE3 payload checks, zstd level-1 pipe streaming, PTY raw-mode/resize handling, 4,096-entry op-ID replay protection, and resumable BLAKE3 file copy.
> 4. Support heterogeneous compute targets (`aws-ec2`, `bare-metal`, `macos`, `container`) via pluggable `NodeReadinessProbe` checks and provider-neutral `node-provider/v1` schemas.
> 5. Keep pure-client operator laptops free of remote-execution attack surface by never installing `kleya-noded` unless explicitly enabled.
>
> ## Non-goals
>
> - Owning an `iroh` endpoint, host keys, or peer enrollment transport (owned by `kleyad`).
> - Supporting legacy SSH provisioning, launch templates, or OpenSSH keypair management.
> - Providing OCI containers, namespaces, or privilege sandboxing beyond the configured development user's OS trust boundary.
> - Managing distributed filesystems or S3 storage (owned by `kleya-spaced`).
>
> ---
>
> ## System shape
>
> ```text
> Operator Workstation                                    Remote Compute Node
> ────────────────────                                    ───────────────────
> kleya CLI ── stdio JSON-RPC (node-provider/v1) ──▶      kleyad (0 cloud SDKs)
>   │            kleya-node-aws (EC2/SSM/KMS)               │ 0600 AF_UNIX (IPC v1)
>   │            kleya-node-hetzner / gcp / docker          ▼
>   │                                                     node-daemon (kleya-noded)
>   └── 0600 AF_UNIX ──▶ local kleyad ══ kleya/node/1 ══▶   bus_client ─ readiness
>                                                           storage ─ process ─ copy
>                                                           (links node-core + kleya-ipc)
> ```
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The development account, installed software, and submitted jobs share one OS trust boundary on the Node.
>
> **Decisions**
>
> - *Separate pluggable `kleya-noded` binary.* **Isolate the ~4,000+ lines of process, PTY, staging, and file-copy logic in `kleya-noded` behind `kleyad`.** Prevents execution bugs or restarts from dropping `kleyad` or active `kleya-spaced` NFSv3 mounts and removes remote-exec handlers entirely from operator laptops.
> - *Out-of-process stdio JSON-RPC compute provider plugins (`node-provider/v1`).* **Move `aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, and `aws-sdk-kms` out of `kleya-cli` into `kleya-node-aws`.** Keeps `kleya` thin, lets Spaces ignore compute providers completely, preserves `unsafe_code = "forbid"`, and lets first-party or third-party providers plug in without recompiling `kleya`.
> - *`paired-controller-only` bus auth policy.* **Delegate peer authentication to `kleyad`'s post-quantum `HostBinding` check before accepting any `kleya/node/1` session.** Eliminates duplicated cryptographic verification in `kleya-noded`.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/01-protocol-and-readiness.md` (Add)

> # 01 — Protocol, Replay Protection and Readiness
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> On startup `kleya-noded` connects to `kleyad.sock`, completes `BusHello { ipc_version: 1, client_kind: "capability", revision }`, and sends `RegisterCapability { capability: "nodes", instance: "default", alpn: "kleya/node/1", route_key: null, auth_policy: "paired-controller-only", control_socket: "<run>/caps/nodes/default.sock", revision, ipc_version: 1 }`. If `kleyad` restarts, `kleya-noded` reconnects with jittered backoff (200 ms to 2 s) and re-registers automatically.
>
> ---
>
> ## Stream roles and control framing (`kleya/node/1`)
>
> Each accepted `BusResponse::SessionOpened` on `kleya/node/1` has already been post-quantum-authenticated by `kleyad` against a `paired` `HostBinding`. The first bidirectional stream (claimed via `BusResponse::StreamReady` on `kleyad-streams.sock`) carries four-byte big-endian length-prefixed UTF-8 JSON `NodeFrame` messages capped at `64 KiB` (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, or `store`), preceded by one-byte-length build revision verification (refusing mismatched `kleya` / `kleya-noded` revisions unless `KLEYA_ALLOW_REVISION_MISMATCH=1`). Dedicated unidirectional streams claimed from `kleyad-streams.sock` carry a leading role byte:
>
> | Role | Direction | Purpose |
> |---|---|---|
> | `1` (`INPUT`) | Controller → Node | Foreground program stdin / PTY keystrokes |
> | `2` (`OUTPUT`) | Node → Controller | Foreground program stdout / merged PTY output |
> | `3` (`STDERR`) | Node → Controller | Foreground program stderr (pipe mode) |
> | `4` (`MACHINE`) | Controller → Node | `RemoteMachine` JSON document (`<= 1 MiB`) |
> | `5` (`JOB`) | Controller → Node | `RemoteJob` JSON document (`<= 64 KiB`) |
> | `6` (`SCRIPT`) | Controller → Node | Optional `RemoteJob` Bash script (`<= 1 MiB`) |
> | `7` (`FETCH`) | Node → Controller | `copy` regular file bytes from Node |
> | `8` (`STORE`) | Controller → Node | `copy` regular file bytes to Node |
>
> ---
>
> ## Replay protection, start semantics and readiness
>
> - **Pipelined readiness and stream-arrival start:** The controller sends `Check` followed immediately by `Start { id, request }` (where `request` is a `NodeRequest`) and waits for `Ready(true)` before opening any data stream. `kleya-noded` answers `Check` first and closes the session without starting work if not ready. An operation is recorded as begun in the 4,096-entry in-memory op-ID replay ring only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, or `STORE`); `Fetch` changes nothing on the Node and is never recorded as begun, while `Terminal` carries no controller stream and begins on read. A duplicate begun op-ID closes the session.
> - **Pluggable `NodeReadinessProbe`:** `NodeDaemonConfig.readiness` selects how `Check` evaluates readiness for the host's `NodeKind`:
>   - `cloud-init`: verifies `cloud-init status` completed successfully and confirms no OpenSSH listener or unmasked SSH activation unit exists (default on `aws-ec2` Nodes).
>   - `immediate`: reports `Ready(true)` immediately once `kleya-noded` is initialized (default on `bare-metal`, `macos`, and `container` Nodes).
>   - `command`: executes a configured literal argv probe with a 5-second timeout and maps exit code 0 to `Ready(true)`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `kleya-noded` runs under the target development user account with no elevated privileges.
>
> **Decisions**
>
> - *Pluggable readiness probes.* **Replace hardcoded AL2023 `cloud-init` checks with `NodeReadinessProbe` (`cloud-init`, `immediate`, `command`).** Enables bare-metal Linux servers, macOS machines, and containers to run `kleya-noded` identically to cloud VMs.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/02-machine-and-jobs.md` (Add)

> # 02 — Machine Settings, Jobs and Terminal Adapters
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> `kleya-noded` owns persistent `RemoteMachine` configuration, snapshot `RemoteJob` execution, and external `TerminalAdapter` creation using the canonical schemas in [`../../canonical-types.schema.json`](../../canonical-types.schema.json).
>
> ---
>
> ## Machine settings (`RemoteMachine`)
>
> `RemoteMachine` is a full replacement document (`<= 1 MiB`, strict UTF-8 JSON, no unknown fields, duplicate keys, or NULs). Omitted `cwd` means home, `env` and `files` default to empty, and absent/null `terminal` means none. Managed file keys require a literal `.config/` prefix under the development user's home (excluding Kleya state) and reject absolute paths, traversal, symlinks, and unmanaged collisions. `kleya-noded` verifies `Payload.blake3`, stages privately, checks existing managed file digests against local edits, writes owner-only replacements, removes omitted unchanged managed files, journals transitions for crash rollback before serving work, and activates the revision by content digest across reboots.
>
> ## Job execution (`RemoteJob`)
>
> `RemoteJob` (`<= 64 KiB` JSON plus optional relative regular script `<= 1 MiB`) verifies declared lengths and 64-hex `BLAKE3` digests (`Payload.blake3`) before staging. Omitted `cwd` inherits active machine `cwd` or home, resolved strictly within home with no symlink escape. Steps execute with `HOME`, `USER`, `LANG`, and tool `PATH` (never inheriting controller, SSH, AWS, or session credentials), running the optional script via `/bin/bash -e` followed by `RemoteArgv` entries in order with stdin closed. Stop at first failure and clean up staged inputs.
>
> ## Terminal adapters (`TerminalAdapter`)
>
> A `TerminalAdapter` in `RemoteMachine` launches a remote terminal executable via literal argv (never through a shell), returning either a one-line reference or a Rex JSON session ID within 30 seconds (`<= 64 KiB` output, no control characters). On the controller side, `kleya node terminal HANDLE --local-adapter FILE -- PROGRAM [ARG...]` reads a trusted local adapter JSON (`<= 1 MiB`) and spawns the local terminal running `kleya node harness --pty` pinned to the resolved provider context, immutable host ID, and verified scope (`--expected-account` and `KLEYA_EXPECTED_ACCOUNT`).
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Optional external terminals such as Rex are installed independently on the target host before `kleya node terminal` invokes them.
>
> **Decisions**
>
> - *Preserve `RemoteMachine`, `RemoteJob`, and `TerminalAdapter` schemas verbatim.* **Keep existing validated document shapes unchanged across the `kleya-noded` extraction.** Avoids gratuitous churn for operator JSON files while isolating execution in `node-daemon`.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/03-process-io-and-terminals.md` (Add)

> # 03 — Process I/O, Compression and Terminal Lifecycle
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> `kleya-noded` supervises foreground `exec`, `harness`, and interactive login shell processes over role-tagged `UnixStream` bridges from `kleyad`.
>
> ---
>
> ## Pipe and PTY rules
>
> - **Backpressure and gathering:** Bound queued bytes to `256 KiB` per channel with independent backpressure so `NodeFrame` control messages (resize, cancel, exit status) remain responsive under output load. Gather program output into writes up to `256 KiB` and flush whenever the child has nothing more ready.
> - **Compression (`zstd` level 1):** Pipe-mode `exec` and `harness` compress `INPUT`, `OUTPUT`, and `STDERR` as one standard zstd frame each unless `KLEYA_NO_COMPRESSION=1` is set on the controller. Senders flush blocks whenever their source drains so interactive lines never stall; readers reject frames declaring windows above `8 MiB` or truncated frames. PTY sessions, shells, job steps, and uploaded documents are uncompressed.
> - **Pipe vs. PTY lifecycle:** Pipe mode preserves opaque non-UTF-8 bytes, closes only child stdin on `INPUT` FIN, and drains `OUTPUT` and `STDERR` through FIN before sending `Finished(status)`. PTY mode requires a local controller terminal, forwards initial `TerminalSize` (`rows`, `cols`), `TERM`, `Resize` (`TerminalSize`) events, and raw keystrokes (including Ctrl-C), merges stdout/stderr, and restores controller terminal state on every exit path.
> - **Cancellation:** On `Cancel` or session disconnect, `kleya-noded` signals the attached process group (`SIGTERM`), waits up to 5 seconds, then sends `SIGKILL` and reaps remaining group members, cancelling pending job steps.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Process-group termination manages cooperative tools and harnesses; deliberate daemonization remains outside this lifecycle guarantee.
>
> **Decisions**
>
> - *Keep compression inside `kleya-noded` and `kleya` CLI, not `kleyad`.* **Let `kleyad` bridge raw bytes while capabilities choose framing and zstd compression.** Keeps `kleyad` minimal and avoids double-compressing already-compressed `.spack` or `zstd` streams.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/04-file-copy.md` (Add)

> # 04 — Streaming BLAKE3 File Copy
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> `kleya node copy HANDLE SOURCE DEST [--force] [--resume]` transfers one regular file per operation between the controller and `kleya-noded` using role `7` (`FETCH`) or role `8` (`STORE`) streams bridged via `kleyad`, verified end-to-end with `BLAKE3`.
>
> ---
>
> ## Transfer, atomic placement and resume rules
>
> - **Path and source checks:** `kleya-noded` opens paths as the development user (relative to standalone command `cwd`, expanding leading `~` / `~/` to home, following symlinks as a command would) and refuses non-regular sources without blocking. Known refusals (existing destination without `--force`, missing/unwritable directory) return before any data stream opens.
> - **Streaming and compression:** Both ends stream `256 KiB` pieces with at most four queued (bounded memory, no upper file-size limit) wrapped in one zstd frame unless `KLEYA_NO_COMPRESSION=1`. Lengths, offsets, and `BLAKE3` digests always measure uncompressed bytes; a truncated zstd frame fails the transfer.
> - **Atomic placement:** Receivers stage into `.kleya-copy-<6-random>` in the destination directory, verify byte count and whole-file `BLAKE3` digest against `Sent(Sum)`, apply permission bits masked to `0777` (no ownership or timestamp mutation), `fsync` the file, rename to the final name, and `fsync` the directory. On mismatch, disconnect, or cancel, remove the temporary file. Forced copies replace destination symlinks atomically; directory destinations receive the source basename.
> - **Resumable downloads (`--resume`):** Downloads stage in `DEST.kleya-part` under an exclusive lock verified for owner UID and inode identity before connecting. After readiness, `kleya` hashes the partial file off the runtime thread (cancellable within one piece) and sends `(size, blake3)` in `Fetch.resume`. `kleya-noded` continues from that offset only if its leading bytes match the prefix digest, restarting from 0 otherwise; final verification always checks the whole file. Uploads do not resume.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Destination filesystems support atomic same-directory `rename` and POSIX advisory file locks (`flock`).
>
> **Decisions**
>
> - *Retain dedicated role 7/8 streaming over `kleyad-streams.sock`.* **Keep single-file copy in `kleya-noded` independent of `kleya-spaced`.** Allows operators to copy files to or from Nodes that do not enable Spaces.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/05-compute-provider-plugins.md` (Add)

> # 05 — Compute Provider Plugins (`node-provider/v1`) and `kleya-node-aws`
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** nodes
>
> **Read first:** [`../../cli/specs/02-capability-lifecycle.md`](../../cli/specs/02-capability-lifecycle.md) and [`canonical-types.schema.json`](canonical-types.schema.json).
>
> Compute provisioning for Nodes is implemented by out-of-process Tier 2 plugin binaries named `kleya-node-<provider>` installed in `capabilities.bin_dir`. Plugins communicate with `kleya` CLI over line-delimited UTF-8 JSON-RPC on stdin/stdout (`protocol = "node-provider/v1"`, capped at `FRAME_MAX = 65_536` bytes per line; diagnostic logs write exclusively to stderr).
>
> ---
>
> ## Wire protocol (`node-provider/v1`)
>
> `kleya` spawns `kleya-node-<provider>` once per provisioning command (after verifying `bin_dir` ownership and non-group/world-writable permissions), sends sequential `NodeProviderRequest` lines with monotonic `id` values, and reads matching `NodeProviderResponse` lines:
>
> | Method (`NodeProviderRequest.kind`) | Purpose | Response (`NodeProviderResponse`) |
> |---|---|---|
> | `describe-provider` | Returns `NodeProviderInfo` (`provider`, `protocol`, `version`, `node_kinds`, `enrollment_modes`) | `provider-info` |
> | `enrollment-preflight` | Verifies cloud prerequisites for `--enrollment secret` and returns pinned `delivery_key` + verified `scope` | `preflight` |
> | `launch` | Validates `NodeLaunchSpec` + opaque `provider_config` (from `[providers.<name>]`), submits creation (or returns dry-run plan), returns `ProviderNode` | `launched` |
> | `wait-running` | Polls `ProviderNodeId` until `ProviderNodeState == "running"` within `timeout_seconds` | `node` |
> | `list` | Lists Kleya-managed `ProviderNode` records in the resolved scope | `nodes` |
> | `describe` | Fetches one `ProviderNode` by `ProviderNodeId` | `node` |
> | `find-by-nonce` | Recovers interrupted launches matching `launch_nonce` | `nodes` |
> | `terminate` | Submits authoritative termination for `ProviderNodeId` | `ok` |
> | `enrollment-seal` | Seals a 32-byte base64 secret for `(delivery_key, host_id, nonce, controller, node_endpoint)` | `sealed` |
> | `cancel` | Requests immediate abort of an in-flight `wait-running` or API poll before EOF teardown | `ok` |
>
> On SIGINT, `kleya` writes `cancel`, waits up to 2 seconds for graceful exit, then closes stdin and terminates the child.
>
> ---
>
> ## Reference AWS provider (`kleya-node-aws`)
>
> `crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:
>
> - **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `instance_type` (default `m8g.xlarge`), `market` (`spot` / `on-demand`, default `spot`), `spot_type` (`one-time` / `persistent`), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), and `install_ghostty_terminfo` (`true`). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, profiles, env vars) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.
> - **Root volume encryption:** Before `RunInstances`, resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` setting `Encrypted = true` and `DeleteOnTermination = true` without a custom `KmsKeyId` (selecting the region's AWS-managed `aws/ebs` key). Root filesystems, `/tmp`, and `/var/tmp` remain encrypted at the EBS block layer even in regions where account-level EBS encryption by default is disabled.
> - **Zero-ingress networking & tags:** Reuses or creates the egress-only `kleya-service` security group (zero inbound rules), requires IMDSv2, omits EC2 `KeyName` and launch templates, uses `launch_nonce` as the `RunInstances` idempotency `ClientToken`, and tags instances with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`.
> - **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret` and `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`), masks OpenSSH units, and implements `enrollment-preflight` (STS 12-digit account check, IAM single-role instance profile check, KMS symmetric key check via `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - A 2–5 ms local process spawn for `kleya-node-<provider>` is negligible compared to cloud control-plane API latencies (150 ms to 15 s).
> - Third-party providers (Hetzner, GCP, Proxmox, Docker, Tart) can be implemented in any language speaking line-delimited `node-provider/v1` UTF-8 JSON over stdin/stdout.
>
> **Decisions**
>
> - *Stdio JSON-RPC (`node-provider/v1`) over compile-time Cargo features or dynamic `.so` plugins.* **Run compute providers as short-lived out-of-process child binaries discovered in trusted `bin_dir`.** Eliminates cloud compute SDKs from `kleya` CLI, preserves `unsafe_code = "forbid"`, isolates Spaces from compute providers completely, and allows third-party providers without recompiling Kleya.
> - *Keep AWS root volume encryption in `kleya-node-aws`.* **Apply AWS-managed EBS root encryption uniformly on all EC2 launches.** Protects `/tmp`, `/var/tmp`, and Node root volumes regardless of whether Spaces is enabled.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/canonical-types.schema.json` (Add)

Create `.specs/nodes/specs/canonical-types.schema.json` containing the Draft 2020-12 definitions in `Type changes` below.

---

## Type changes

Create `.specs/nodes/specs/canonical-types.schema.json` (reusing `RemoteMachine`, `RemoteJob`, `RemoteArgv`, `TerminalAdapter`, `Blake3Digest`, `IrohEndpointId`, `CapabilityName`, and `PluginName` from root [`canonical-types.schema.json`](../../canonical-types.schema.json)):

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://kleya.dev/schemas/nodes-canonical-types.schema.json",
  "title": "kleya-noded and node-provider/v1 canonical types",
  "description": "Configuration, readiness probes, kleya/node/1 wire frames, and node-provider/v1 stdio JSON-RPC messages.",
  "$defs": {
    "NodeReadinessProbe": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "cloud-init" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "immediate" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "argv"],
          "properties": {
            "kind": { "const": "command" },
            "argv": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv" }
          }
        }
      ]
    },
    "NodeDaemonConfig": {
      "type": "object",
      "additionalProperties": false,
      "required": ["readiness", "state_dir"],
      "properties": {
        "readiness": { "$ref": "#/$defs/NodeReadinessProbe" },
        "state_dir": { "type": "string", "minLength": 1 },
        "kleyad_socket": { "type": ["string", "null"], "minLength": 1 }
      }
    },
    "Payload": {
      "type": "object",
      "additionalProperties": false,
      "required": ["size", "blake3"],
      "properties": {
        "size": { "type": "integer", "minimum": 0, "maximum": 1048576 },
        "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "Sum": {
      "type": "object",
      "additionalProperties": false,
      "required": ["size", "blake3"],
      "properties": {
        "size": { "type": "integer", "minimum": 0 },
        "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "TerminalSize": {
      "type": "object",
      "additionalProperties": false,
      "required": ["rows", "cols"],
      "properties": {
        "rows": { "type": "integer", "minimum": 1, "maximum": 65535 },
        "cols": { "type": "integer", "minimum": 1, "maximum": 65535 }
      }
    },
    "NodeRequest": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "document"],
          "properties": {
            "kind": { "const": "configure" },
            "document": { "$ref": "#/$defs/Payload" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "document"],
          "properties": {
            "kind": { "const": "apply" },
            "document": { "$ref": "#/$defs/Payload" },
            "script": {
              "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/Payload" }]
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "argv", "zstd"],
          "properties": {
            "kind": { "const": "run" },
            "argv": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv" },
            "pty": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/TerminalSize" }] },
            "term": { "type": ["string", "null"] },
            "zstd": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "size"],
          "properties": {
            "kind": { "const": "shell" },
            "size": { "$ref": "#/$defs/TerminalSize" },
            "term": { "type": ["string", "null"] }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "argv"],
          "properties": {
            "kind": { "const": "terminal" },
            "argv": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "path", "zstd"],
          "properties": {
            "kind": { "const": "fetch" },
            "path": { "type": "string", "minLength": 1 },
            "resume": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/Sum" }] },
            "zstd": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "path", "name", "mode", "force", "zstd"],
          "properties": {
            "kind": { "const": "store" },
            "path": { "type": "string", "minLength": 1 },
            "name": { "type": "string", "minLength": 1 },
            "mode": { "type": "integer", "minimum": 0, "maximum": 511 },
            "force": { "type": "boolean" },
            "zstd": { "type": "boolean" }
          }
        }
      ]
    },
    "NodeFrame": {
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "check" } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "ready"], "properties": { "kind": { "const": "ready" }, "ready": { "type": "boolean" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "id", "request"],
          "properties": {
            "kind": { "const": "start" },
            "id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "request": { "$ref": "#/$defs/NodeRequest" }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["kind", "step"], "properties": { "kind": { "const": "step" }, "step": { "type": "integer", "minimum": 0, "maximum": 65535 } } },
        { "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "step-done" } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "status"], "properties": { "kind": { "const": "finished" }, "status": { "type": "integer" } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "reference"], "properties": { "kind": { "const": "created" }, "reference": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "reason"], "properties": { "kind": { "const": "invalid" }, "reason": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "reason"], "properties": { "kind": { "const": "failed" }, "reason": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "size"], "properties": { "kind": { "const": "resize" }, "size": { "$ref": "#/$defs/TerminalSize" } } },
        { "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "cancel" } } },
        { "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "drained" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "size", "mode", "offset"],
          "properties": {
            "kind": { "const": "file" },
            "size": { "type": "integer", "minimum": 0 },
            "mode": { "type": "integer", "minimum": 0, "maximum": 511 },
            "offset": { "type": "integer", "minimum": 0 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "sum"],
          "properties": {
            "kind": { "const": "sent" },
            "sum": { "$ref": "#/$defs/Sum" }
          }
        }
      ]
    },
    "ProviderNodeId": {
      "type": "string",
      "description": "Provider-neutral immutable compute resource identifier (e.g. EC2 i-..., Hetzner server ID, container ID).",
      "minLength": 1,
      "maxLength": 128
    },
    "ProviderNodeState": {
      "type": "string",
      "enum": ["pending", "running", "stopping", "stopped", "terminated", "unknown"]
    },
    "ProviderNode": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "scope", "node_id", "state", "managed"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "scope": { "type": "string", "minLength": 1 },
        "node_id": { "$ref": "#/$defs/ProviderNodeId" },
        "name": { "type": ["string", "null"], "minLength": 1, "maxLength": 63 },
        "state": { "$ref": "#/$defs/ProviderNodeState" },
        "managed": { "type": "boolean" },
        "summary": { "type": ["string", "null"] }
      }
    },
    "NodeProviderInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "protocol", "version", "node_kinds", "enrollment_modes"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "protocol": { "const": "node-provider/v1" },
        "version": { "type": "string", "minLength": 1, "maxLength": 64 },
        "node_kinds": {
          "type": "array",
          "minItems": 1,
          "items": { "enum": ["aws-ec2", "bare-metal", "macos", "container"] }
        },
        "enrollment_modes": {
          "type": "array",
          "minItems": 1,
          "items": { "enum": ["secret", "fingerprint"] }
        }
      }
    },
    "NodeLaunchSpec": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "launch_nonce", "controller", "enrollment", "enabled_capabilities", "dry_run", "provider_config"],
      "properties": {
        "name": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" },
        "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "enrollment": { "enum": ["secret", "fingerprint"] },
        "delivery_key": { "type": ["string", "null"], "minLength": 1 },
        "instance_type": { "type": ["string", "null"], "minLength": 1 },
        "market": { "enum": ["spot", "on-demand", null] },
        "enabled_capabilities": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" }
        },
        "dry_run": { "type": "boolean" },
        "provider_config": { "type": "object" }
      }
    },
    "NodeProviderRequest": {
      "description": "Line-delimited UTF-8 JSON-RPC request from kleya CLI to kleya-node-<provider>.",
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "describe-provider" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "enrollment-preflight" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "spec"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "launch" }, "spec": { "$ref": "#/$defs/NodeLaunchSpec" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "timeout_seconds", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "wait-running" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "list" }, "name": { "type": ["string", "null"] }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "describe" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "launch_nonce", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "find-by-nonce" }, "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "terminate" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "provider_config": { "type": "object" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["id", "protocol", "kind", "delivery_key", "host_id", "nonce", "controller", "node_endpoint", "secret_b64", "provider_config"],
          "properties": {
            "id": { "type": "integer", "minimum": 1 },
            "protocol": { "const": "node-provider/v1" },
            "kind": { "const": "enrollment-seal" },
            "delivery_key": { "type": "string", "minLength": 1 },
            "host_id": { "$ref": "#/$defs/ProviderNodeId" },
            "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "node_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "secret_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
            "provider_config": { "type": "object" }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "cancel" } } }
      ]
    },
    "NodeProviderResponse": {
      "description": "Line-delimited UTF-8 JSON-RPC response from kleya-node-<provider> to kleya CLI.",
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["id", "kind"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "ok" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "info"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "provider-info" }, "info": { "$ref": "#/$defs/NodeProviderInfo" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "scope", "delivery_key"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "preflight" }, "scope": { "type": "string", "minLength": 1 }, "delivery_key": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "dry_run_summary"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "launched" }, "dry_run_summary": { "type": ["string", "null"] }, "node": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/ProviderNode" }] } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "node"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "node" }, "node": { "$ref": "#/$defs/ProviderNode" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "nodes"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "nodes" }, "nodes": { "type": "array", "items": { "$ref": "#/$defs/ProviderNode" } } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "envelope_b64"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "sealed" }, "envelope_b64": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "kind", "code", "message"], "properties": { "id": { "type": "integer", "minimum": 1 }, "kind": { "const": "error" }, "code": { "enum": ["config-invalid", "not-found", "timeout", "unmanaged", "provider", "cancelled"] }, "message": { "type": "string", "minLength": 1 } } }
      ]
    }
  }
}
```

---

## Implementation notes

1. Create `crates/node-core` holding `RemoteMachine`, `RemoteJob`, `TerminalAdapter`, `RemoteArgv`, `NodeFrame`, `NodeRequest`, the 4,096-entry op-ID replay ring, and the `node-provider/v1` JSON-RPC schema types (`ProviderNodeId`, `ProviderNode`, `NodeLaunchSpec`, `NodeProviderInfo`, `NodeProviderRequest`, `NodeProviderResponse`).
2. Move `crates/kleya-cli/src/remote/{storage,process,terminal,codec,copy}.rs` and session execution from `daemon.rs` into `crates/node-daemon` (`kleya-noded`), replacing direct `iroh::Connection` stream calls with `kleya-ipc` (`kleyad.sock` + `kleyad-streams.sock` claim tokens).
3. Convert the EC2/SSM/IAM/KMS provisioning code from `crates/kleya-aws/src/{client,ec2,ec2/service,mapping,error}.rs` and controller enrollment (`crates/kleya-aws/src/enrollment.rs:20`) into standalone binary crate `crates/kleya-node-aws` implementing `node-provider/v1`, deleting legacy SSH template and keypair code, adding encrypted root EBS block-device mappings, and retiring `crates/kleya-aws`.
4. Update `crates/kleya-bootstrap-assets/assets/install_service.sh` to install and enable `kleyad.service` + `kleya-noded.service` (plus optional `kleya-enroll-aws`, `kleya-spaced`, and `nfs-utils`) and remove legacy `setup_devbox.sh.j2` SSH forwarding helpers (`session.py`).
5. Add `node-daemon` (`kleya-noded`) and `kleya-node-aws` to `Cargo.toml` workspace members and `cargo-dist` release targets in `blake3.sum`.

---

## Merge plan

1. Merge after [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and [CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md) have landed, once `node-core`, `node-daemon` (`kleya-noded`), and `kleya-node-aws` ship and pass R3 + R1 checks.
2. Apply the `01-domain-model.md`, `04-provider-port.md`, `05-bootstrap-rendering.md`, `06-launch-and-connect.md`, `08-testing.md`, and `12-remote-service.md` blocks and bump each page's `**Date:**`.
3. Create `.specs/nodes/README.md`, `.specs/nodes/specs/00-overview.md` through `05-compute-provider-plugins.md`, and `.specs/nodes/specs/canonical-types.schema.json` from the blocks above.
4. Flip this file's `**Status:**` to `Merged · **Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, update relative canonical links from `../` to `../../`, and move its `.specs/README.md` entry under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- All compute Nodes running `kleya-noded` run a local `kleyad` instance reachable via `kleyad.sock`.

**Decisions**

- *Name the compute capability `Nodes` (`kleya-noded`) with pluggable `kleya-node-<provider>` compute plugins.* **Adopt `Nodes` for remote compute targets across EC2, Hetzner, GCP, bare metal, containers, and macOS hosts.** Avoids collision with `jj` workspaces inside Spaces and generalizes cleanly beyond AWS EC2 boxes.
- *Drop legacy SSH and EC2 launch-template support in the Nodes clean break.* **Remove SSH `KeyStore`, `TemplateSpec`, `launch --ssh`, and `kleya template` from `kleya-core`, `kleya-cli`, and `kleya-node-aws`.** Eliminates dual code paths and keeps the Nodes capability focused on post-quantum `kleya/core/1` + `kleya/node/1` transport.
- *Keep AWS root volume encryption in `kleya-node-aws`.* **Apply AWS-managed EBS root encryption uniformly to all EC2-launched Nodes.** Protects `/tmp`, `/var/tmp`, and Node root volumes regardless of whether Spaces is enabled.

**Open questions**

- (None at this stage.)

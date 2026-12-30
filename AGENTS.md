# AGENTS.md — `kleya`

Guidance for coding agents working in the `kleya` repository. Read the relevant sections of [`.specs/`](.specs/README.md) before modifying code, contracts, or documentation.

- **Canonical specifications (sole source of truth):** [`.specs/README.md`](.specs/README.md)
- **Quick agent orientation & setup:** [`ONBOARDING.md`](ONBOARDING.md)
- **Contributor & release workflows:** [`CONTRIBUTING.md`](CONTRIBUTING.md)
- **User-facing guides & CLI reference:** [`docs/README.md`](docs/README.md)
- **Packaged agent skill:** [`skills/using-kleya/SKILL.md`](skills/using-kleya/SKILL.md)

---

## 1. Specification Map (`.specs/`)

`.specs/` is the only authoritative source of requirements, wire/IPC contracts, and JSON Schemas. Start with [`.specs/00-overview.md`](.specs/00-overview.md), then read the global and package-specific pages for the area you are changing.

### Global Specifications & Guidelines

| File | Scope |
|---|---|
| [`.specs/00-overview.md`](.specs/00-overview.md) | Purpose, goals, non-goals, system shape, and scope summary |
| [`.specs/01-domain-model.md`](.specs/01-domain-model.md) | Newtypes, regexes, entity tables, and component domain pointers |
| [`.specs/02-cli-surface.md`](.specs/02-cli-surface.md) | Commands, flags, env vars, stream/output conventions, and exit codes |
| [`.specs/03-configuration.md`](.specs/03-configuration.md) | Multi-format loader (TOML/YAML/JSON/JSONC), precedence, and validation |
| [`.specs/05-bootstrap-rendering.md`](.specs/05-bootstrap-rendering.md) | AL2023 Node bootstrap rendering, Ghostty terminfo, size budgets, overrides |
| [`.specs/06-launch-and-connect.md`](.specs/06-launch-and-connect.md) | Launch orchestration, `kleya/core/1` enrollment, `kleya/node/1` connect, termination |
| [`.specs/07-error-model.md`](.specs/07-error-model.md) | `Error` enum, exit-code mapping, and plugin/adapter boundaries |
| [`.specs/08-testing.md`](.specs/08-testing.md) | Test tiers, loopback E2E, Floci, snapshots, coverage floor, and CI matrix |
| [`.specs/11-credentials-and-sso.md`](.specs/11-credentials-and-sso.md) | Session auth (`kleya-auth-aws` + `kleya-auth-<name>`), keyring namespaces, credential isolation |
| [`.specs/architecture-principles.md`](.specs/architecture-principles.md) | Crate layout, hexagonal layering, dependency graph, runtime model, compile-time invariants |
| [`.specs/development-guidelines.md`](.specs/development-guidelines.md) | Tiger Style, defensive coding, named limits, `jj` workflow, hooks, and DoD |
| [`.specs/design-guidelines.md`](.specs/design-guidelines.md) | Terminal UX, stream discipline, confirmations, accessibility, and design DoD |
| [`.specs/canonical-types.schema.json`](.specs/canonical-types.schema.json) | Shared Draft 2020-12 JSON Schema for domain primitives, config, session grants, and errors |

> **Deprecated pages (do not implement against):** [`.specs/04-provider-port.md`](.specs/04-provider-port.md) (superseded by [`.specs/nodes/specs/05-compute-provider-plugins.md`](.specs/nodes/specs/05-compute-provider-plugins.md)) and [`.specs/12-remote-service.md`](.specs/12-remote-service.md) (superseded by `.specs/core/` and `.specs/nodes/`).

### Component Package Specifications

| Package | Index & Schema | Specification Pages |
|---|---|---|
| **Core (`kleyad`)** | [`.specs/core/README.md`](.specs/core/README.md)<br>[`canonical-types.schema.json`](.specs/core/specs/canonical-types.schema.json) | [`00-overview`](.specs/core/specs/00-overview.md) · [`01-identity-and-enrollment`](.specs/core/specs/01-identity-and-enrollment.md) · [`02-transport-and-alpn-router`](.specs/core/specs/02-transport-and-alpn-router.md) · [`03-capability-bus-ipc`](.specs/core/specs/03-capability-bus-ipc.md) · [`04-supervision-and-updates`](.specs/core/specs/04-supervision-and-updates.md) |
| **CLI (`kleya`)** | [`.specs/cli/README.md`](.specs/cli/README.md)<br>[`canonical-types.schema.json`](.specs/cli/specs/canonical-types.schema.json) | [`00-overview`](.specs/cli/specs/00-overview.md) · [`01-command-tree`](.specs/cli/specs/01-command-tree.md) · [`02-capability-lifecycle`](.specs/cli/specs/02-capability-lifecycle.md) · [`03-provisioning-and-orchestration`](.specs/cli/specs/03-provisioning-and-orchestration.md) · [`04-local-library`](.specs/cli/specs/04-local-library.md) |
| **Nodes (`kleya-noded`, `kleya-node-aws`)** | [`.specs/nodes/README.md`](.specs/nodes/README.md)<br>[`canonical-types.schema.json`](.specs/nodes/specs/canonical-types.schema.json) | [`00-overview`](.specs/nodes/specs/00-overview.md) · [`01-protocol-and-readiness`](.specs/nodes/specs/01-protocol-and-readiness.md) · [`02-machine-and-jobs`](.specs/nodes/specs/02-machine-and-jobs.md) · [`03-process-io-and-terminals`](.specs/nodes/specs/03-process-io-and-terminals.md) · [`04-file-copy`](.specs/nodes/specs/04-file-copy.md) · [`05-compute-provider-plugins`](.specs/nodes/specs/05-compute-provider-plugins.md) · [`06-library`](.specs/nodes/specs/06-library.md) · [`07-tasks`](.specs/nodes/specs/07-tasks.md) |
| **Spaces (`kleya-spaced`)** | [`.specs/spaces/README.md`](.specs/spaces/README.md)<br>[`canonical-types.schema.json`](.specs/spaces/specs/canonical-types.schema.json) | [`00-overview`](.specs/spaces/specs/00-overview.md) · [`01-domain-model`](.specs/spaces/specs/01-domain-model.md) · [`02-namespace-and-vcs`](.specs/spaces/specs/02-namespace-and-vcs.md) · [`03-sparse-storage-and-s3`](.specs/spaces/specs/03-sparse-storage-and-s3.md) · [`04-mesh-and-credentials`](.specs/spaces/specs/04-mesh-and-credentials.md) · [`05-loopback-nfs-and-recovery`](.specs/spaces/specs/05-loopback-nfs-and-recovery.md) · [`06-ipc-and-daemon`](.specs/spaces/specs/06-ipc-and-daemon.md) · [`08-local-copy`](.specs/spaces/specs/08-local-copy.md) · [`09-host-files`](.specs/spaces/specs/09-host-files.md) |

### Change Spec Workflow

- Put proposed behavioral/architectural changes in [`.specs/changes/`](.specs/changes/) before implementation when drafting RFCs or multi-part deltas.
- Completed historical change specs live in [`.specs/changes/merged/`](.specs/changes/merged/) (indexed in [`.specs/README.md#change-specs`](.specs/README.md#change-specs)).
- When observable behavior, CLI flags, config fields, or wire/IPC types change, update the owning `.specs/` page, its `canonical-types.schema.json`, user docs under [`docs/`](docs/README.md), and [`skills/using-kleya/`](skills/using-kleya/SKILL.md) together.

---

## 2. Workspace Architecture & Hard Boundaries

`kleya` is a 16-crate hexagonal Rust workspace shipping 6 binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) across two plugin tiers:

- **Tier 1 (long-running capability daemons):** `kleya-noded` and `kleya-spaced` communicate with `kleyad` over owner-only `0600` `AF_UNIX` sockets (`kleya-ipc` `v1`).
- **Tier 2 (short-lived stdio JSON-RPC plugins):** `kleya-node-<provider>` (`node-provider/v1`), `kleya-enroll-<provider>` (`enroll-provider/v1`), and `kleya-auth-<name>` (`describe`/`issue`), discovered only from trusted `bin_dir` paths.

### Crate-to-Spec Map

| Crate | Binary | Role | Owning Specs |
|---|---|---|---|
| `crates/kleya-core` | lib | Shared primitives, config, `Error`, `limits.rs`, `sources`, `remote`, pure bootstrap render | Global `.specs/01..07`, `architecture-principles` |
| `crates/kleya-bootstrap-assets` | lib | Embedded AL2023 bootstrap templates, service guard, Ghostty terminfo (zero workspace deps) | `.specs/05-bootstrap-rendering.md` |
| `crates/kleya-ipc` | lib | Versioned `AF_UNIX` capability bus (`v1`), runtime paths, trusted `bin_dir` checks | `.specs/core/specs/03-capability-bus-ipc.md` |
| `crates/kleya-net` | lib | **Sole** `iroh` 1.7 crate; PQC enrollment (`kleya/core/1`), ALPN + `route_key` router | `.specs/core/specs/01..02` |
| `crates/kleya-daemon` | `kleyad` | Headless Core daemon; owns single `iroh` `Endpoint`, bus, and capability supervision | `.specs/core/` |
| `crates/kleya-enroll-aws` | `kleya-enroll-aws` | `enroll-provider/v1` IMDSv2 + KMS `Decrypt` one-shot helper for EC2 `--enrollment secret` | `.specs/core/specs/01-identity-and-enrollment.md` |
| `crates/kleya-auth-aws` | lib | Lightweight AWS SSO + STS `GetCallerIdentity` session auth for `kleya` | `.specs/11-credentials-and-sso.md` |
| `crates/kleya-cli` | `kleya` | Thin operator/agent CLI over `kleya-ipc` and Tier 2 stdio plugins | `.specs/cli/`, `.specs/02-cli-surface.md` |
| `crates/node-core` | lib | `kleya/node/1` frames, readiness probes, `RemoteMachine`/`RemoteJob`, `node-provider/v1` types | `.specs/nodes/` |
| `crates/library-store` | lib | Applies a Library to a home directory or a project, for `kleya` and `kleya-noded`: ownership record, merge, journal, home lock | `.specs/nodes/specs/06-library.md`, `.specs/cli/specs/04-local-library.md`, `.specs/architecture-principles.md` |
| `crates/node-daemon` | `kleya-noded` | Remote Node capability daemon: `.config/`, PTY/pipe `exec` & `harness`, resumable BLAKE3 `copy`, tasks and their supervisors | `.specs/nodes/specs/01..04`, `07-tasks.md` |
| `crates/kleya-node-aws` | `kleya-node-aws` | Reference `node-provider/v1` plugin (EC2/SSM/IAM/KMS/STS) + Floci & `insta` tests | `.specs/nodes/specs/05-compute-provider-plugins.md` |
| `crates/space-core` | lib | Spaces domain model, hybrid PQ crypto, FastCDC, `.spack`, leases, `jj`/`git` helpers | `.specs/spaces/specs/01..04` |
| `crates/space-s3` | lib | S3-compatible `ObjectStore` adapter (`If-Match`, `If-None-Match`, `Range`) | `.specs/spaces/specs/03-sparse-storage-and-s3.md` |
| `crates/space-nfs` | lib | Pure-Rust loopback `MOUNTv3`/`NFSv3` server (zero FUSE) + encrypted `redb` cache | `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` |
| `crates/space-daemon` | `kleya-spaced` | Per-Space capability daemon, S3 sync worker, local copies, local control IPC | `.specs/spaces/specs/06-ipc-and-daemon.md`, `08-local-copy.md` |

### Non-Negotiable Dependency & Security Invariants

1. **Crate isolation is compiler-enforced** (see [`.specs/architecture-principles.md#dependency-graph`](.specs/architecture-principles.md#dependency-graph)):
   - `kleya-core`, `node-core`, and `space-core` import **no** cloud SDKs, `iroh`, or OS mount crates.
   - `kleyad` (`kleya-daemon`) and `kleya-net` import **zero** cloud SDKs; `kleya-net` is the **only** crate that depends on `iroh`.
   - `kleya-cli` links only `kleya-auth-aws` (SSO/STS) and **zero** compute SDKs (`ec2`/`ssm`/`iam`/`kms`), **zero** `iroh`, **zero** `space-nfs`, **zero** `redb`, and **zero** `aws-sdk-s3`.
   - `library-store` is the only crate that writes a Library into a home directory or a project. It imports **no** network, cloud or OS mount crate, starts no program, and does not know `RemoteMachine`.
   - Spaces crates never depend on `node-core` or any compute provider plugin.
   - Do not reintroduce the retired monolithic `kleya-aws` crate; keep AWS split across `kleya-auth-aws`, `kleya-node-aws`, and `kleya-enroll-aws`.
2. **Post-quantum & BLAKE3 crypto discipline:**
   - Peer trust and signing use hybrid `Ed25519 + ML-DSA-65`; key exchange uses `ML-KEM-768` + `BLAKE3-XOF`; encryption uses `ChaCha20-Poly1305`.
   - Release updates enforce TLS 1.3 `X25519MLKEM768` and verify `blake3.sum` with **no** SHA-256 fallback.
   - Never log secrets, private key material, or unredacted session grant values.
   - Keep `kleyad` free of ambient operator credentials; close inherited FDs above stderr before building daemon Tokio runtimes.
3. **AWS SDK policy:** Never downgrade 1.x AWS SDKs in `Cargo.lock`; adapt calls inside the owning adapter/plugin crate only.

---

## 3. Coding Discipline (Tiger Style & Terminal UX)

Follow [`.specs/development-guidelines.md`](.specs/development-guidelines.md) and [`.specs/design-guidelines.md`](.specs/design-guidelines.md) across all crates:

- **Toolchain:** Rust `1.100.1` ([`rust-toolchain.toml`](rust-toolchain.toml)), edition 2021. Targets: `{x86_64,aarch64}-unknown-linux-gnu` (`min-glibc-version = "2.34"`) and `aarch64-apple-darwin` (no `x86_64` macOS).
- **Workspace lints ([`Cargo.toml`](Cargo.toml)):** `unsafe_code = "forbid"`, `missing_docs = "warn"`, `clippy::pedantic = "warn"`, and `deny` on `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, and `dbg_macro`. Any narrow `#[allow(...)]` in production code requires an inline justification comment.
- **Tiger Style review rules:**
  - Prioritize **safety → performance → developer experience**. Make side effects and partial-failure resource cleanup explicit in execution order.
  - Cap functions at **70 lines** and lines at **100 columns**.
  - Put at least **two meaningful assertions** in non-trivial functions (precondition + postcondition); encode relationships between constant bounds as compile-time `const _: () = assert!(...)`.
  - Define every bound as a named constant with units in [`crates/kleya-core/src/limits.rs`](crates/kleya-core/src/limits.rs) (or the owning component's `limits.rs`). No magic numbers.
  - Validate inputs at entry into typed newtypes (`PluginName`, `CapabilityName`, `Blake3Digest`, `IrohEndpointId`, `SpaceName`, etc.); use `serde(deny_unknown_fields)` on config structs.
  - Keep one `thiserror` `Error` enum per crate; map every new domain error to an explicit exit code in [`crates/kleya-cli/src/exit_code.rs`](crates/kleya-cli/src/exit_code.rs) per [`.specs/07-error-model.md`](.specs/07-error-model.md) with tests.
  - Propagate cancellation cleanly via `wait_or_cancel` (SIGINT cancels `node-provider/v1` child RPCs, bus requests, and active operations).
- **Terminal UX ([`.specs/design-guidelines.md`](.specs/design-guidelines.md)):**
  - Reserve **stdout** strictly for command results, single-document `--json` envelopes (`JsonList`/`JsonData`), and completion scripts. Route all `tracing` diagnostics to **stderr**.
  - In `kleya-cli`, print only through [`output.rs`](crates/kleya-cli/src/output.rs), which escapes control characters in text from other hosts. Clippy denies the print macros and standard streams in every crate; an exception is narrow and says why its text is safe.
  - Confirmations default negative, name the verb and exact target, and flush before reading.
  - Convey meaning without color or cursor animation; restore raw TTY mode on every exit path.

---

## 4. Verification, Testing & CI Gate

See [`.specs/08-testing.md`](.specs/08-testing.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md) for the full test matrix.

### Required Local / CI Checks

Pre-push hooks ([`lefthook.yml`](lefthook.yml)) and [`.github/workflows/ci.yml`](.github/workflows/ci.yml) run:

```bash
cargo metadata --locked --format-version 1 > /dev/null   # CI only, first: Cargo.lock is current
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --workspace --no-fail-fast
cargo llvm-cov nextest --workspace --fail-under-lines 50
cargo deny check
```

### Testing & Workflow Rules

- **Boundary & negative coverage:** Test `limit - 1`, `limit`, and `limit + 1` at every named bound, and pair positive tests with failure/rejection tests.
- **No mocking IPC or databases:** Use in-memory port fakes (`space-core::fakes`), fake stdio `node-provider/v1` binaries, and real loopback daemons (`kleyad`, `kleya-noded`, `kleya-spaced`, loopback `NFSv3`). Respect concurrency groups in [`.config/nextest.toml`](.config/nextest.toml).
- **Snapshots (`insta`):** Bootstrap snapshots live in `crates/kleya-node-aws/`. Inspect changes with `cargo insta review`; never regenerate blindly.
- **Mutation testing:** When adding domain validators or parsers, update [`.mutants.toml`](.mutants.toml) and verify with `cargo mutants --config .mutants.toml --file <changed file>`. Without `--config` it does not read that file.
- **Library adapters:** After a change to `node-core::library::harness` or `node-core::library::config`, run [`tools/library-harness-check/`](tools/library-harness-check/README.md) with real harnesses on a throwaway Node.
- **Optional AWS emulator (Floci):** `crates/kleya-node-aws/tests/floci_node_lifecycle.rs` is `#[ignore]` and runs against local Docker Floci (advisory in CI). **Do not** provision real AWS resources or publish releases as routine verification.
- **Non-Rust CI workflows:**
  - Changes to `skills/using-kleya/`, `scripts/package_skill.py`, `scripts/install-skill.sh`, or `release-skill.yml` trigger [`.github/workflows/skill-package.yml`](.github/workflows/skill-package.yml). Keep `release-skill.yml` jobs at `contents: read`.
  - Changes to `tools/windows-session/` trigger [`.github/workflows/windows-session.yml`](.github/workflows/windows-session.yml).
  - Pure docs/spec edits (`**.md`, `docs/`, `.specs/`) skip Rust CI — verify all relative markdown links, `#anchors`, and JSON Schema `$ref`s manually.
  - After changing any workflow action ref or running `dist generate --mode=ci`, run `gh actions-lock` and `gh actions-lock --verify` to keep [`.github/workflows/actions.lock`](.github/workflows/actions.lock) in sync.

---

## 5. Version Control (`jj`-First) & Agent Guardrails

- **Prefer `jj`** in this colocated checkout (plain `git` also works if needed):
  - Inspect `jj status` and `jj diff` before making changes.
  - Keep changes independently testable; describe commits with `jj describe -m "<type>(<scope>): <subject>"` using Conventional Commits (`feat`, `fix`, `refactor`, `test`, `docs`, `chore`, `ci`, `release`) and start separate work with `jj new`.
- **Never** run destructive history operations (`jj abandon`, `jj op restore`, `jj git fetch --force`, `git reset --hard`) without explicit user confirmation. Preserve unrelated local revisions.
- **Do not push** to `origin` or cut/push release tags unless explicitly instructed by the user.
- **Never suppress a failing check** to finish a task. Report exact commands run, observed outcomes, any verification gaps, and residual state.

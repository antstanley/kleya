# kleya — Design Overview

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya` is a small Rust CLI that bootstraps AWS EC2 spot instances as Claude-Code-ready development boxes. After one-time provider setup, `kleya launch` requires no flags or operator config file. It provisions an Amazon Linux 2023 ARM box with a persistent Kleya service, installs the agent toolchain (zsh, tmux, git, rust, node, jj, python, uv, Claude Code) and prints a connect hint.

This document is the entry point. Detail pages are linked from each section.

---

## Problem

Operators who drive agentic coding sessions on disposable cloud boxes need a reproducible way to launch, attach to, and tear down a development environment. The legacy approach was a shell pipeline (`launch.sh`) wrapping `aws ec2 …` calls — untyped, hard to test, AWS-only, and brittle to refactor. `kleya` replaces it with a typed, testable, port/adapter-shaped Rust CLI so:

- Fixed inputs produce repeatable bootstrap text. The remote installation fetches packages and installers that can change independently.
- The cloud provider is a swappable port — `kleya-core` does not depend on `aws-sdk-ec2`.
- Failures map to typed errors and stable exit codes that operators (and agents) can script against.

---

## Goals

1. Launch with built-in compute defaults. Automatic enrollment requires provider delivery setup. Explicit fingerprint enrollment skips that requirement.
2. Reach a Claude-Code-ready remote (zsh, tmux, rust, node, jj, python, uv, Claude Code, server-side `xterm-ghostty` terminfo) via a single embedded user-data script.
3. Create and reuse an egress-only service security group. Only SSH launches reconcile keys and templates and use the SSH group.
4. Provider port (`CloudCompute`) in `kleya-core`; the EC2 implementation lives in `kleya-aws`. Adding a non-AWS backend is a new crate.
5. Bound instance polling, TCP probes and bootstrap payload sizes.
6. Parse four file formats into typed configuration and apply command overrides in dispatch.
7. Stable exit codes mapping each `Error` variant to a documented integer.
8. Observe cancellation during instance, TCP readiness and bootstrap waits.

## Non-goals

- Native Windows execution of the main CLI remains outside scope. The Linux CLI under WSL can use a separately packaged Windows Credential Manager helper.
- Multi-region orchestration in a single command — one region per invocation.
- Spot interruption recovery / re-launch.
- Non-AWS provider implementations.
- Cost reporting.
- WireGuard and general mesh routing remain outside scope. SSH reachability is required only for the legacy route.
- Region or partition discovery. Region validation checks syntax only.
- Automatic migration or cleanup of existing launch templates. Selecting `default` leaves differently named templates alone.

---

## System shape

```
┌──────────────────────────────────────────────────────────────────────────┐
│                              kleya-cli (bin)                             │
│  clap_args ─ config_loader ─ logging ─ dispatch ─ ssh_probe ─ FsKeyStore │
└──────────┬─────────────────────────────────────────────┬─────────────────┘
           │ Arc<dyn CloudCompute>      Arc<dyn KeyStore>│
           ▼                                             ▼
┌────────────────────────────────┐       ┌────────────────────────────────┐
│           kleya-aws            │       │          kleya-core            │
│  AwsEc2: impl CloudCompute     │       │  ports/        commands/       │
│  — aws-sdk-ec2 + aws-sdk-ssm   │       │  model/        bootstrap/      │
│  — error mapping → adapter()   │       │  config/       limits/  util/  │
└────────────────────────────────┘       │  test_support/ (feature-gated) │
                                         └────────────────┬───────────────┘
                                                          │ include_str!
                                                          ▼
                                       ┌────────────────────────────────┐
                                       │     kleya-bootstrap-assets     │
                                       │  setup_devbox.sh.j2            │
                                       │  ghostty.terminfo, session.py  │
                                       │  service.sh, install_service.sh│
                                       └────────────────────────────────┘
```

- **`kleya-cli`** parses argv, loads config, builds adapter instances, and dispatches subcommand orchestration.
- **`kleya-core`** holds all domain types, ports, and orchestration. It reads an optional bootstrap override and keeps AWS SDK types outside core.
- **`kleya-aws`** implements `CloudCompute` against the AWS SDK. SDK failures wrap into `kleya_core::Error::Adapter`.
- **`kleya-bootstrap-assets`** embeds the user-data template, Ghostty terminfo, optional session helper, and service bootstrap helpers (`service.sh`, `install_service.sh`) via `include_str!`.

---

## Detail pages

| Page | Topic |
|---|---|
| [01-domain-model.md](01-domain-model.md) | Newtypes, regexes, entity tables, lifecycles for instance / template / key |
| [02-cli-surface.md](02-cli-surface.md) | Commands, flags, environment variables, exit codes |
| [03-configuration.md](03-configuration.md) | Multi-format loader, precedence, canonical schema, validation, round-trip |
| [04-provider-port.md](04-provider-port.md) | `CloudCompute` and `KeyStore` traits; idempotency contract; AWS adapter mapping |
| [05-bootstrap-rendering.md](05-bootstrap-rendering.md) | User-data template, ghostty terminfo, size budgets, override semantics |
| [06-launch-and-connect.md](06-launch-and-connect.md) | Launch orchestration, key lifecycle, connect flow, SSH probe, cloud-init wait, cancellation |
| [07-error-model.md](07-error-model.md) | `Error` enum, exit-code mapping, adapter boundary |
| [08-testing.md](08-testing.md) | Fakes, fixtures, snapshots and CI |
| [Design guidelines](design-guidelines.md) | Terminal behavior and acceptance |
| [architecture-principles.md](architecture-principles.md) | Crate layout, hexagonal layering, dependency graph, runtime/process model |
| [development-guidelines.md](development-guidelines.md) | Tiger-style rules, named limits, hooks, CI, release |
| [11-credentials-and-sso.md](11-credentials-and-sso.md) | AWS credentials chain, profile / region resolution, SSO + `aws login` console-credentials via cached tokens, why kleya never owns login |
| [12-remote-service.md](12-remote-service.md) | Enrollment, machine settings, job execution and terminal sessions |
| [canonical-types.schema.json](canonical-types.schema.json) | JSON Schema for every domain entity referenced above |

---

## Scope summary

| Area | Implementation | Notes |
|---|---|---|
| Cloud provider | AWS EC2 via `aws-sdk-ec2` + `aws-sdk-ssm` | `CloudCompute` port is provider-neutral; no other adapter exists in this branch |
| Platforms | Unix CLI on Linux (x86_64 and aarch64) and macOS (aarch64) | Windows support is confined to the native credential helper invoked through WSL interoperability. SSH and process replacement stay on Unix. |
| Configuration | TOML / YAML / JSON / JSONC | Same `Config` struct via serde; validated identically across formats |
| Bootstrap | Embedded `setup_devbox.sh.j2` rendered via `minijinja` | Ghostty terminfo installed server-side via `tic` |
| Key storage | `FsKeyStore` at `~/.config/kleya/keys` (0700; pem 0600) | Ed25519, OpenSSH format, EC2-style MD5-of-DER-SPKI fingerprints |
| Concurrency | `tokio` current-thread runtime | SIGINT propagates via `CancellationToken` → `Error::Cancelled` (exit 130) |
| SSH attachment | [TCP and socket forwards, rsync push and optional session grants](06-launch-and-connect.md#argv-assembly) | [Session authorization](11-credentials-and-sso.md#session-provider-contract) is independent of provisioning. |
| Telemetry | `tracing` + `tracing-subscriber` | Default text; `--log-format json` switches layers |
| Release | `cargo-dist`, tag-triggered | Targets: `{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin`. The Linux installer requires glibc 2.34 (Amazon Linux 2023), checked against the built binaries. |

---

## Assumptions and open questions

**Assumptions**

- The operator has working AWS credentials reachable through `aws-config`'s default chain (env vars, profile, SSO cached token, native `aws login` sessions, `credential_process` helpers, web-identity OIDC, or IMDS). Authentication itself happens outside kleya — `aws sso login`, `aws login`, `aws configure`, `aws-vault`, `granted`, etc. See [11-credentials-and-sso.md](11-credentials-and-sso.md).
- Automatic template creation requires a default VPC and subnet. Missing resources produce `NoDefaultVpc` or `NoSubnetInDefaultVpc`.
- The user's Ghostty client recognises `xterm-ghostty` locally; this design only installs the terminfo server-side.
- Docker is available for running Floci in CI when the AWS-shaped test tier is enabled.
- The operator's local clock is approximately correct (AWS SDK request signing depends on it).

**Decisions**

- *Single-tool repo, single spec layer.* **All canonical specs live under `.specs/` with no per-app layer.** `kleya` is one CLI binary built from a four-crate workspace; the global / per-app split would be ceremony without a second app to anchor it.
- *No x86_64 macOS release.* **Releases are not built for `x86_64-apple-darwin`.** `kleya update` on a source build for it refuses with the list of released targets.
- *Provider-neutral core.* **`kleya-core` never depends on `aws-sdk-*`.** This makes adding a non-AWS adapter a new sibling crate rather than a `kleya-core` refactor; see [architecture-principles.md](architecture-principles.md).

**Open questions**

- Should the default SSH ingress rule remain open to all IPv4 addresses?

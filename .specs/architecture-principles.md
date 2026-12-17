# Architecture Principles

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya` is a four-crate Rust workspace shaped as a hexagonal (ports / adapters) application: domain logic and traits live in `kleya-core`; AWS-specific I/O lives in `kleya-aws`; the CLI binary that wires them together lives in `kleya-cli`; embedded assets live in `kleya-bootstrap-assets`. The rule is one-way dependency flow inward toward `kleya-core`; no provider SDK ever crosses the port boundary.

---

## Workspace layout

```
kleya/
├── Cargo.toml                       # workspace manifest + dependency catalog
├── rust-toolchain.toml              # pinned 1.100.1
├── clippy.toml                      # pedantic-adjacent lints
├── deny.toml                        # cargo-deny config (licenses + advisories)
├── lefthook.yml                     # pre-push hook
├── crates/
│   ├── kleya-core/                  # domain + ports; no provider SDKs
│   │   ├── src/error.rs
│   │   ├── src/limits.rs
│   │   ├── src/config.rs
│   │   ├── src/credentials.rs       # SSH preset policy
│   │   ├── src/forward.rs           # typed forwards and sync paths
│   │   ├── src/parsed_config.rs     # validated config view
│   │   ├── src/json_envelope.rs     # versioned list output
│   │   ├── src/model/               # InstanceId, KeyName, Region, TemplateSpec, …
│   │   ├── src/ports/               # CloudCompute, KeyStore, Clock, IdGen
│   │   ├── src/commands/            # LaunchService, ConnectService, …
│   │   ├── src/bootstrap/           # pure render + encode for user-data
│   │   ├── src/test_support/        # InMemoryCompute, InMemoryKeyStore (feature-gated)
│   │   └── src/util.rs              # wait_or_cancel — shared async helper
│   ├── kleya-aws/                   # CloudCompute impl backed by aws-sdk-ec2
│   │   ├── src/client.rs            # shared SDK loader and EC2 test wrapper
│   │   ├── src/ec2.rs               # CloudCompute impl
│   │   ├── src/mapping.rs           # SDK ↔ core type mapping
│   │   └── tests/floci/             # Floci-backed integration tests
│   ├── kleya-cli/                   # the `kleya` binary
│   │   ├── src/main.rs              # ~30 lines: parse → SIGINT handler → dispatch
│   │   ├── src/clap_args.rs         # clap derive types only
│   │   ├── src/config_loader.rs     # multi-format loader
│   │   ├── src/dispatch.rs          # match Cmd { ... } orchestration
│   │   ├── src/attachment.rs        # preview, sync and exec
│   │   ├── src/session.rs           # session provider and remote helper protocol
│   │   ├── src/ssh_probe.rs         # probe_ssh_ready + wait_cloud_init
│   │   ├── src/key_store_fs.rs      # filesystem KeyStore impl
│   │   ├── src/exit_code.rs         # Error → i32
│   │   └── src/logging.rs           # tracing-subscriber setup
│   └── kleya-bootstrap-assets/      # embeds setup_devbox.sh.j2 + ghostty.terminfo
│       ├── src/lib.rs
│       └── assets/
│           ├── setup_devbox.sh.j2
│           ├── ghostty.terminfo
│           └── session.py
├── .specs/                          # contracts, schema and guidelines
│   └── changes/                     # proposed changes
├── docs/
│   ├── e2e-aws.md                   # manual live checks
│   └── superpowers/plans/           # implementation history
├── .github/workflows/
│   ├── ci.yml                       # Rust: fmt, clippy, nextest with llvm-cov, deny, floci
│   ├── skill-package.yml            # packages the agent skill, tests its installer
│   ├── windows-session.yml          # exercises the Windows session bridge
│   ├── release.yml                  # cargo-dist; tag-triggered
│   ├── release-skill.yml            # packages the agent skill for a release
│   └── release-skill-backfill.yml   # manual; adds the skill to an existing release
├── scripts/
│   ├── package_skill.py             # builds the .skill archive
│   └── install-skill.sh             # installs the skill across detected agents
├── skills/
│   └── using-kleya/                 # SKILL.md + supporting docs
├── ONBOARDING.md
├── README.md
└── CONTRIBUTING.md
```

The kleya-cli package builds the `kleya` executable. The dist configuration selects four target triples and a shell installer.

---

## Dependency graph

```text
kleya-cli  -> kleya-aws, kleya-core
kleya-aws  -> kleya-core
kleya-core -> kleya-bootstrap-assets
```

Both CLI and adapter construct AWS clients. The following rules cover workspace dependencies.

1. The only workspace dependency of `kleya-core` is `kleya-bootstrap-assets`.
2. `kleya-aws` depends on `kleya-core` only. It must never reference `kleya-cli`. The `client::build_ec2_client(region, endpoint_url)` signature is shaped to support the Floci emulator override without `kleya-core` knowing.
3. `kleya-cli` is the only crate allowed to build adapter instances and inject them into core services. Tests live throughout but the wiring is here.
4. `kleya-bootstrap-assets` has zero workspace dependencies — it's a thin `include_str!` crate.

A clippy lint or build assertion catching `aws_sdk_*` references in `kleya-core` is out of scope; the rule is enforced by review.

---

## Hexagonal layering

```
                 ┌──────────────────────────────────────────────┐
                 │                  Drivers                     │
                 │  clap_args ─▶ dispatch ─▶ ConnectService …   │
                 │              (in kleya-cli)                  │
                 └──────────────────────┬───────────────────────┘
                                        │ injects adapters via Arc<dyn …>
                                        ▼
                 ┌──────────────────────────────────────────────┐
                 │                  Domain                      │
                 │  commands/ ─ model/ ─ bootstrap/ ─ config/   │
                 │  ports/ define trait CloudCompute, KeyStore  │
                 │              (in kleya-core)                 │
                 └──────────────────────┬───────────────────────┘
                                        │ impl CloudCompute for AwsEc2
                                        ▼
                 ┌──────────────────────────────────────────────┐
                 │                Adapters                      │
                 │  AwsEc2 ─ aws-sdk-ec2 + aws-sdk-ssm          │
                 │  FsKeyStore ─ std::fs + ssh-key + md-5       │
                 │       (in kleya-aws, kleya-cli)              │
                 └──────────────────────────────────────────────┘
```

- **Drivers** (top): the CLI parses input, builds adapter instances, and hands them to domain services. Dispatch also selects the AWS profile. The CLI owns confirmation, provider calls for session grants, file transfer and process replacement.
- **Domain** orchestrates port calls. It uses Tokio timers and reads the optional bootstrap file. AWS SDK calls and process replacement stay outside core.
- **Adapters** (bottom): own provider and key-store I/O. `AwsEc2` for the EC2 + SSM side, `FsKeyStore` for the filesystem side. SDK errors translate to `kleya_core::Error::Adapter`. The key store returns core errors directly.

The split is testable: command-level integration tests in `kleya-core/tests/` exercise the domain against `InMemoryCompute` + `InMemoryKeyStore` with no AWS dependency.

---

## Runtime model

- **Async runtime.** `#[tokio::main(flavor = "current_thread")]` — the CLI does not need the multi-thread scheduler. Readiness, bootstrap and rsync use Tokio. File reads for configuration and keys, prompts and session setup subprocesses can block the executor.
- **Cancellation.** Main shares a token with instance and TCP polling through wait_or_cancel. Bootstrap SSH uses a separate select against the same token and an overall timeout.
- Instance polling bounds elapsed time and attempts. The SSH probe checks elapsed time before each attempt. Template and instance listing consume SDK paginators.
- **Process replacement on `connect`.** The CLI's `Cmd::Connect` arm and the `--connect` post-launch path use `std::os::unix::process::CommandExt::exec()` to replace kleya with ssh. Ctrl-C from then on goes to ssh, not kleya; ssh's exit code becomes kleya's exit code. This is the source of the Unix-only restriction.

---

## Module-level conventions in `kleya-core`

| Module | Role |
|---|---|
| `error` | One `Error` enum; `Result<T, E = Error>` alias; `adapter(provider, source)` constructor |
| `limits` | Shared bounds, SDK timing constants and compile-time assertions. Session-specific limits reside in the CLI. |
| `config` | `serde(deny_unknown_fields)` structs + `Config::validate()` |
| `credentials` and `forward` | Preset selection, SSH option validation, endpoint normalization and transfer paths |
| `parsed_config` | Validated config, provider parsing and path expansion |
| `json_envelope` | Versioned list result |
| `model/` | Newtypes with constructor validation; `Lazy<Regex>` for static patterns |
| `ports/` | Port traits and concrete SystemClock and AdjAnimalIdGen implementations |
| `commands/` | One module per cloud command family, orchestrating calls through the ports |
| `bootstrap/` | Pure `render` + `encode_user_data*`; no I/O |
| `test_support/` | Feature-gated `InMemoryCompute`, `InMemoryKeyStore`, `FakeClock`, `FakeIdGen` |
| `util` | Shared async helpers (`wait_or_cancel`); nothing provider-specific |

Core imports no provider SDK. LaunchService reads the optional override with `tokio::fs::read`. The pure renderer receives text and performs no file access.

---

## Module-level conventions in `kleya-aws`

| Module | Role |
|---|---|
| `client` | `load_config(region, endpoint_url, profile)` supplies one configuration for EC2 and SSM. `build_ec2_client` wraps it for Floci |
| `ec2` | `AwsEc2` struct + `CloudCompute` impl + `build_request_launch_template_data` |
| `mapping` | `map_instance(&aws_sdk_ec2::types::Instance) -> Option<Instance>` |
| `error` | `AwsError` enum + `From<AwsError> for kleya_core::Error` |
| `tests/floci/` | Floci-backed integration tests gated by the presence of `KLEYA_TEST_FLOCI` |

Dispatch constructs AwsEc2 from EC2 and SSM clients and the selected region.

---

## Module-level conventions in `kleya-cli`

| Module | Role |
|---|---|
| `main.rs` | Argv parse, tracing init, SIGINT handler, dispatch entry, exit-code translation. ~30 lines. |
| `clap_args.rs` | `clap::Parser` / `clap::Subcommand` derive types only — no logic |
| `config_loader.rs` | Multi-format config load + path resolution |
| `dispatch.rs` | `run(cli, cancel)` → `match cli.command { ... }`; builds services and adapters |
| [attachment.rs](../crates/kleya-cli/src/attachment.rs) | Merge session and forwarding options, preview, prepare grants, sync, check and exec |
| [session.rs](../crates/kleya-cli/src/session.rs) | Destination consent, provider calls, remote setup and cleanup |
| `ssh_probe.rs` | TCP-22 probe and `cloud-init status --wait` runner |
| `key_store_fs.rs` | `FsKeyStore: KeyStore` impl |
| `exit_code.rs` | `code_for(&Error) -> i32` |
| `logging.rs` | `tracing-subscriber` init (text vs. JSON layer) |
| `tests/` | `cli_smoke.rs`, `config_roundtrip.rs`, `key_store_fs.rs`, `help.rs`, `streams.rs` |

`main.rs` stays tiny on purpose — everything that has a unit test lives in `dispatch.rs` or below, so `main` is the glue you can read at a glance.

---

## Compile-time invariants

In `kleya-core/src/limits.rs`:

```rust
const _: () = assert!(LAUNCH_POLL_INTERVAL_SECONDS <= LAUNCH_WAIT_SECONDS_MAX);
const _: () = assert!(SSH_PROBE_INTERVAL_SECONDS <= SSH_PROBE_TIMEOUT_SECONDS);
const _: () = assert!(AWS_RETRY_BACKOFF_BASE_MS <= AWS_RETRY_BACKOFF_CAP_MS);
const _: () = assert!(USER_DATA_GZIP_BYTES_MAX <= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(USER_DATA_BASE64_BYTES_MAX >= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(TAG_KEY_BYTES_MAX > 0 && TAG_VALUE_BYTES_MAX > 0);
```

Anyone tweaking a limit that breaks these relationships sees a compile error, not a runtime surprise.

---

## Logging shape

[crates/kleya-cli/src/logging.rs](../crates/kleya-cli/src/logging.rs):

A valid `RUST_LOG` filter wins. Otherwise the filter uses `kleya=info,warn`,
with debug for one verbosity flag and trace for two or more. JSON mode selects the JSON formatter.
Both text and JSON formatters write to stderr and suppress the target. The environment filter affects diagnostics only.
See [terminal design](design-guidelines.md) for output rules and
[development guidelines](development-guidelines.md) for contributor obligations.

## Assumptions and open questions

**Assumptions**

- The main CLI requires Linux or macOS for process replacement on connect. Only the Credential Manager helper runs natively on Windows, invoked from Linux under WSL.
- A current-thread tokio runtime is sufficient. Synchronous setup can delay delivery of the cancellation signal.
- The four crates fit naturally on the dependency graph above. A future provider crate (`kleya-gcp`, `kleya-hetzner`) follows the same shape as `kleya-aws` — depend on `kleya-core` only, expose one struct that implements `CloudCompute`.

**Decisions**

- *Hexagonal layering enforced by crate boundaries, not just module names.* **The compiler refuses to import `aws_sdk_ec2` from `kleya-core` because the dependency isn't in `kleya-core/Cargo.toml`.** This is a stronger guarantee than a clippy lint.
- *`kleya-cli` is the only DI site.* **All `Arc<dyn CloudCompute>` and `Arc<dyn KeyStore>` constructions happen in `dispatch::run` / `dispatch::run_with`.** Tests use `run_with` to inject in-memory fakes; production uses `run` which builds the AWS-backed adapters.
- *Asset ownership.* **Isolated the embedded files in one crate.** Core supplies the shared render inputs for both CLI paths.
- *Runtime.* **Selected a current-thread executor.** CLI waits yield to Tokio while the signal listener remains active.
- *Process replacement (`execvp`) on `connect`.* **Cleaner Ctrl-C, ssh exit code passes through.** The alternative — spawn and wait — leaves kleya as ssh's parent and complicates signal handling.

**Open questions**

- (None at this stage.)

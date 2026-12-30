# Architecture Principles

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya` is a multi-crate hexagonal Rust workspace shipping modular core, CLI, capability, and provider binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, and `kleya-enroll-aws`). Shared primitives live in `kleya-core`; the versioned local Unix-socket bus contract lives in `kleya-ipc`; transport and post-quantum peer authentication live in `kleya-net` (`kleyad`); lightweight operator AWS SSO/STS auth lives in `kleya-auth-aws` (`kleya`); Nodes domain and `node-provider/v1` types live in `node-core`; Spaces domain types live in `space-core`; and cloud compute provisioning and workload secret decryption live in out-of-process stdio JSON-RPC plugins (`kleya-node-aws`, `kleya-enroll-aws`) with one-way inward dependencies.

---

## Workspace layout

```text
kleya/
├── Cargo.toml                       # workspace manifest + dependency catalog
├── rust-toolchain.toml              # pinned 1.100.1
├── clippy.toml                      # pedantic-adjacent lints
├── deny.toml                        # cargo-deny config (licenses + advisories)
├── lefthook.yml                     # pre-push hook
├── crates/
│   ├── kleya-core/                  # shared domain primitives, config, errors, limits, bootstrap render
│   │   ├── src/error.rs
│   │   ├── src/limits.rs
│   │   ├── src/config.rs            # provider-neutral Config + CapabilitiesCfg
│   │   ├── src/sources.rs           # SessionSource / SessionSources bindings
│   │   ├── src/remote.rs            # RemoteMachine, RemoteJob, TerminalAdapter, wire bounds
│   │   ├── src/parsed_config.rs     # validated config view
│   │   ├── src/json_envelope.rs     # versioned list output
│   │   ├── src/display_text.rs      # escaping of control and bidirectional characters
│   │   ├── src/model/               # primitives (Blake3Digest, IrohEndpointId, CapabilityName, …), instance, region, tag
│   │   ├── src/bootstrap/           # pure render + encode for AL2023 Node user-data
│   │   └── src/util.rs              # wait_or_cancel — shared async helper
│   ├── kleya-bootstrap-assets/      # embeds AL2023 bootstrap templates and helpers
│   │   ├── src/lib.rs
│   │   └── assets/
│   ├── kleya-ipc/                   # versioned AF_UNIX capability bus protocol (v1), safe-Rust stream bridge
│   ├── kleya-net/                   # sole crate depending on iroh 1.7; ML-KEM-768 / ML-DSA-65 enrollment + ALPN router
│   ├── kleya-daemon/                # `kleyad` binary: headless Core daemon (zero cloud SDKs)
│   ├── kleya-auth-aws/              # lightweight AWS SSO + STS GetCallerIdentity verifier for `kleya`
│   ├── kleya-enroll-aws/            # `kleya-enroll-aws` binary: enroll-provider/v1 IMDSv2 + KMS Decrypt helper
│   ├── node-core/                   # Nodes protocol frames, readiness probes, and node-provider/v1 RPC schema
│   ├── library-store/               # applies a Library to a home directory or a project: ownership, merge, journal, lock
│   ├── node-daemon/                 # `kleya-noded` binary: remote Node machine/job/PTY/copy capability daemon
│   ├── kleya-node-aws/              # `kleya-node-aws` binary: node-provider/v1 EC2/SSM/IAM/KMS plugin + Floci tests
│   ├── space-core/                  # Spaces domain model, hybrid PQ crypto, FastCDC, .spack, leases, VCS helpers
│   ├── space-s3/                    # Spaces S3-compatible ObjectStore adapter (If-Match/If-None-Match/Range)
│   ├── space-nfs/                   # Spaces pure-Rust loopback MOUNTv3/NFSv3 server + encrypted redb cache
│   ├── space-daemon/                # `kleya-spaced` binary: Spaces capability daemon + local control IPC
│   └── kleya-cli/                   # `kleya` binary: thin operator CLI over kleya-ipc + Tier 2 stdio plugins
│       ├── build.rs                 # embeds KLEYA_REVISION and KLEYA_TARGET
│       ├── src/main.rs              # parse → runtime → SIGINT → dispatch → exit code
│       ├── src/clap_args.rs         # clap derive types only
│       ├── src/config_loader.rs     # multi-format config loader
│       ├── src/dispatch.rs          # top-level command orchestration
│       ├── src/bus.rs               # kleya-ipc v1 client (zero iroh)
│       ├── src/bindings.rs          # paired host binding store helpers
│       ├── src/plugin.rs            # trusted bin_dir discovery + stdio JSON-RPC clients
│       ├── src/node.rs              # node / launch / list / connect / terminate flows
│       ├── src/node_revoke.rs       # local revocation first, then the notice to the Node
│       ├── src/node_revoke/         # then the offer to end its access to Spaces
│       ├── src/space.rs             # space init / attach / mount / unmount / status / ws / scratch / artifact / creds / verify-commit / sign-commit / exec / gc / recover / members / revoke / rotate-keys / daemon flows
│       ├── src/cap.rs               # cap enable / disable / list / status / update flows
│       ├── src/library.rs           # library check / use / run / attach / detach / status flows
│       ├── src/session.rs           # session consent, kleya-auth-aws + kleya-auth-<name> plugins
│       ├── src/envelope.rs          # versioned CLI JSON envelopes
│       ├── src/output.rs            # the only module that prints
│       ├── src/update/              # multi-binary release verification (`blake3.sum`) + atomic swap
│       ├── src/exit_code.rs         # Error → i32
│       └── src/logging.rs           # tracing-subscriber setup
├── .specs/                          # repo-wide contracts, schema, guidelines, and per-component specs
│   ├── core/                        # kleyad contracts & schema
│   ├── cli/                         # kleya CLI contracts & schema
│   ├── nodes/                       # kleya-noded & node-provider/v1 contracts & schema
│   ├── spaces/                      # kleya-spaced contracts & schema
│   └── changes/                     # active proposals and merged/ archive
├── docs/
│   ├── README.md                    # user-facing documentation index
│   ├── getting-started.md           # installation, capabilities, first Node & Space
│   ├── architecture.md              # Core, capability bus, plugins, PQC model
│   ├── configuration.md             # config schema, Space config, env vars
│   ├── library.md                   # skills, MCP servers and plugins on this machine, in projects and on Nodes
│   ├── nodes.md                     # AWS EC2 & bare-metal Nodes, jobs, copy, plugins
│   ├── spaces.md                    # S3/NFSv3 Spaces, workspaces, signing, recovery
│   ├── credentials.md               # session presets, issuer pins, auth plugins
│   ├── cli-reference.md             # complete CLI & companion binary reference
│   ├── troubleshooting.md           # sockets, permissions, KMS, NFSv3, exit 75
│   └── e2e-aws.md                   # manual live AWS & Floci checks
├── .github/release-build-setup.yml  # steps dist runs before each release build: Cargo.lock check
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

The workspace builds six executables (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`). `cargo-dist` packages each across `{x86_64,aarch64}-unknown-linux-gnu` and `aarch64-apple-darwin` under one `blake3.sum` digest manifest, in archives named after the Cargo package. A release that lacks an archive of any of the six is not published. Remote Linux Nodes install `kleyad` plus only the enabled capability binaries (`kleya-noded`, optional `kleya-spaced`) and optional `kleya-enroll-aws` (on AWS EC2 `--enrollment secret` Nodes only); operator workstations install `kleya`, `kleyad`, any locally enabled capabilities (`kleya-spaced`), and any desired compute provider plugins (`kleya-node-aws`) without installing `kleya-noded` or `kleya-enroll-aws`.

---

## Dependency graph

```text
kleya-core                   -> kleya-bootstrap-assets
kleya-ipc                    -> kleya-core
kleya-net                    -> kleya-core, kleya-ipc
kleya-daemon (kleyad)        -> kleya-net, kleya-ipc, kleya-core
kleya-auth-aws               -> kleya-core                                   (aws-config SSO + aws-sdk-sts only)
kleya-enroll-aws             -> kleya-core                                   (IMDSv2 + aws-sdk-kms Decrypt only)
node-core                    -> kleya-core
library-store                -> node-core, kleya-core                        (local files only)
node-daemon (kleya-noded)    -> library-store, node-core, kleya-ipc, kleya-core
kleya-node-aws               -> node-core, kleya-core, kleya-bootstrap-assets (EC2/SSM/IAM/KMS/STS)
space-core                   -> kleya-core
space-nfs                    -> space-core
space-s3                     -> space-core, kleya-core
space-daemon (kleya-spaced)  -> space-core, space-nfs, space-s3, kleya-ipc, kleya-core
kleya-cli (kleya)            -> kleya-core, kleya-ipc, kleya-auth-aws, library-store, node-core, space-core
```

Workspace dependency rules (dev-dependencies for in-process integration harnesses excluded):

1. `kleya-core` depends only on `kleya-bootstrap-assets` (a thin `include_str!` crate with zero workspace dependencies) and imports no cloud SDK, `iroh`, or OS mount crate.
2. `kleyad` (`kleya-daemon`) and `kleya-net` import zero cloud SDKs; `kleya-net` is the sole workspace crate depending on `iroh`.
3. `kleya-cli` links only `kleya-auth-aws` (SSO + STS session auth) and zero compute provisioning SDKs (`aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`), zero `iroh`, zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
4. `kleya-node-aws` isolates AWS EC2/SSM/IAM/KMS/S3 provisioning and AL2023 bootstrap rendering as an out-of-process `node-provider/v1` plugin, whose use of S3 is limited to creating and configuring the bucket for Spaces and never touches an object of a Space; `kleya-enroll-aws` isolates remote EC2 IMDSv2 + KMS decryption as a tiny `enroll-provider/v1` helper.
5. `node-core` and `space-core` depend only on `kleya-core` and import zero network, cloud, or OS-mount crates. `node_core::health` reads the disk, memory and load of its own host, with `rustix` and, on macOS only, `sysinfo`. Spaces never depends on `node-core` or any compute provider plugin.
6. `library-store` is the only crate that writes a Library into a home directory or a project. The adapters in `node-core` stay pure. It imports no network, cloud or OS-mount crate, starts no program, and does not know `RemoteMachine`: `kleya-noded` passes in the variables and paths that its machine settings manage, and `kleya` the variables of its environment, the mounted Spaces, and what `git` and `jj` say about a project.

---

## Hexagonal layering

```text
  ┌─────────────────────────────────────────────────────────────────────────┐
  │                       Operator Workstation                              │
  │  kleya (kleya-cli) ── stdio JSON-RPC ──▶ kleya-node-<p> / kleya-auth-<p>│
  │         │ AF_UNIX (kleya-ipc v1)                                        │
  │         ▼                                                               │
  │  kleyad (kleya-daemon + kleya-net) ◀── AF_UNIX ──▶ kleya-spaced (opt.)  │
  └───────────────────────────┬─────────────────────────────────────────────┘
                              │ QUIC / iroh 1.7 (kleya/core/1, node/1, space/1)
                              ▼
  ┌─────────────────────────────────────────────────────────────────────────┐
  │                       Remote Compute Node                               │
  │  kleyad (kleya-daemon + kleya-net) ── one-shot ──▶ kleya-enroll-<p>     │
  │         │ AF_UNIX (kleya-ipc v1)                                        │
  │         ├──▶ kleya-noded (node-daemon + node-core + library-store)      │
  │         └──▶ kleya-spaced (space-daemon + space-core/s3/nfs, opt.)      │
  └─────────────────────────────────────────────────────────────────────────┘
```

Each binary crate (`kleya-cli`, `kleya-daemon`, `node-daemon`, `space-daemon`, `kleya-node-aws`, `kleya-enroll-aws`) wires only the adapters required by its role, communicating across Tier 1 capability boundaries via `kleya-ipc` (`AF_UNIX`) and across Tier 2 provider/auth/enrollment plugin boundaries via versioned stdio JSON-RPC:

- **Shared and capability domain crates** (`kleya-core`, `node-core`, `space-core`) stay SDK-free, and pure and deterministic apart from `node_core::health` and local files, so unit and state-machine tests run with in-memory fakes.
- **Adapter crates** (`kleya-net`, `kleya-auth-aws`, `library-store`, `space-s3`, `space-nfs`) isolate networking, session auth, the files of harnesses, S3 HTTP, and ONC-RPC/NFSv3 I/O behind typed ports.
- **Executable crates** (`kleya-cli`, `kleya-daemon`, `node-daemon`, `space-daemon`, `kleya-node-aws`, `kleya-enroll-aws`) compose only the adapters needed for their trust boundary.

---

## Runtime model

- **Async runtime.** `kleya` and each daemon construct a bounded Tokio runtime (`kleya` uses `current_thread` for CLI orchestration; daemons close inherited descriptors above standard error before opening sockets). Blocking filesystem or subprocess work stays off hot I/O loops.
- **Cancellation.** `kleya` shares a cancellation token via `wait_or_cancel` so SIGINT cancels active `node-provider/v1` child RPCs (sending `Cancel` before closing stdin), `kleyad.sock` bus requests, `kleya-spaced` IPC calls, Node operations, and Space `exec` invocations cleanly.
- **Core daemon (`kleyad`) and capability bus.** One headless, cloud-SDK-free `kleyad` daemon owns the per-host `iroh` 1.7 `Endpoint` on both operator workstations (auto-started on demand by `kleya`) and remote Nodes (run as `kleyad.service` under systemd). `kleyad` closes inherited descriptors above standard error before building its Tokio runtime, retains no operator credentials except those of AWS in its environment, which it only passes on to the plugin that [seals an enrollment](11-credentials-and-sso.md#environment-of-a-daemon), gives unauthenticated peers a 64 KiB receive window and a place in a bounded queue, defends those queues with source-fairness and QUIC Retry validation, routes per-ALPN QUIC connections to registered capability daemons (`kleya-noded`, `kleya-spaced`) over owner-only `0600` Unix sockets, invokes an optional one-shot `enroll-provider/v1` helper on first boot when `--enrollment secret` is active, and drains closed endpoints within three seconds. Short-lived Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) run as child processes of `kleya` over stdin/stdout JSON-RPC with bounded timeouts and clean cancellation on SIGINT. See [`core/specs/02-transport-and-alpn-router.md`](core/specs/02-transport-and-alpn-router.md) and [`core/specs/03-capability-bus-ipc.md`](core/specs/03-capability-bus-ipc.md).

---

## Module-level conventions in `kleya-core`

| Module | Role |
|---|---|
| `error` | One `Error` enum; `Result<T, E = Error>` alias; `adapter(provider, source)` constructor |
| `limits` | Shared bounds, wire/IPC/timing constants, and compile-time assertions |
| `config` | `serde(deny_unknown_fields)` provider-neutral `Config` and `CapabilitiesCfg` + `Config::validate()` |
| `aws_login` | The files in which the AWS tools keep a login of `aws sso login` or `aws login`: their paths, the lock, the check and the [repair](11-credentials-and-sso.md#the-file-with-the-aws-login), and which login a profile depends on. It asks nobody itself and knows no SDK |
| `sources` | `Provider`, `SessionSource`, `SessionSources`, and duplicate-free source map validation |
| `remote` | `RemoteMachine`, `RemoteJob`, `TerminalAdapter`, and shared wire frame/document bounds |
| `parsed_config` | Validated config view and path expansion |
| `json_envelope` | Versioned `--json` output wrappers (`JsonList`, `JsonData`) |
| `display_text` | `Escaped<T>` (a `Display` wrapper) and `EscapedWriter<W>` (an `io::Write` wrapper) that make text safe for a terminal, and `escape_panics`, which reports a panic through such a writer; no stream of its own |
| `model/` | Validated primitives (`Blake3Digest`, `IrohEndpointId`, `CapabilityName`, `PluginName`, `AlpnName`, `IpcVersion`) plus shared instance, market, region, and tag types |
| `bootstrap/` | Pure `render` + `encode_user_data*` for Node bootstrap scripts; no I/O |
| `util` | Shared async helpers (`wait_or_cancel`); nothing provider-specific |

`kleya-core` imports no provider SDK, `iroh`, or OS mount library.

---

## Split AWS crates (`kleya-auth-aws`, `kleya-node-aws`, `kleya-enroll-aws`)

`kleya-aws` is retired and split by responsibility into three focused crates:

- **`kleya-auth-aws`** (`session.rs` — AWS SSO profile reader + STS `GetCallerIdentity` verification for `kleya` CLI session grants; zero EC2/SSM/IAM/KMS).
- **`kleya-node-aws`** (standalone `node-provider/v1` binary owning `ec2.rs`, `ec2/service.rs`, `mapping.rs`, `client.rs`, AL2023 bootstrap rendering, controller KMS preflight/seal, and Floci tests; installed on operator workstations only).
- **`kleya-enroll-aws`** (standalone `enroll-provider/v1` binary owning `WorkloadIdentity` IMDSv2 + KMS `Decrypt`; installed on AWS EC2 `--enrollment secret` Nodes only).

---

## Module-level conventions in `kleya-cli`

| Module | Role |
|---|---|
| `build.rs`, `build/` | Embed `KLEYA_REVISION` (commit or dirty digest) and `KLEYA_TARGET` at compile time. The build scripts of the daemons use `build/revision.rs` too, so that all binaries of a checkout have the same revision |
| `main.rs` | Argv parse, Tokio runtime builder, tracing init, SIGINT handler, dispatch entry, exit-code translation |
| `clap_args.rs` | `clap::Parser` / `clap::Subcommand` derive types only — no logic |
| `config_loader.rs` | Multi-format config load + path resolution |
| `dispatch.rs` | `run(cli, cancel)` top-level command dispatch |
| [bus.rs](../crates/kleya-cli/src/bus.rs) | `kleya-ipc` `v1` client connecting to `kleyad.sock`, `kleyad-streams.sock`, and `caps/<cap>/<instance>.sock` (zero `iroh` linked in `kleya-cli`) |
| [bindings.rs](../crates/kleya-cli/src/bindings.rs) | Local paired `HostBinding` inspection and resolution |
| [plugin.rs](../crates/kleya-cli/src/plugin.rs) | Trusted `bin_dir` discovery and stdio JSON-RPC clients for `kleya-node-<provider>` (`node-provider/v1`) and `kleya-auth-<name>` (`describe`/`issue`) |
| [node.rs](../crates/kleya-cli/src/node.rs), [space.rs](../crates/kleya-cli/src/space.rs), [cap.rs](../crates/kleya-cli/src/cap.rs) | CLI subcommand orchestration over `kleyad`, compute provider plugins, and local/remote capability sockets |
| [session.rs](../crates/kleya-cli/src/session.rs) | Destination consent, `kleya-auth-aws` + `kleya-auth-<name>` providers, and in-memory session grant issuance |
| [envelope.rs](../crates/kleya-cli/src/envelope.rs) | Versioned CLI `--json` response envelopes |
| [output.rs](../crates/kleya-cli/src/output.rs) | The only module that prints: `line`, `row`, `document`, `raw` on stdout; `hint`, `prompt` on stderr; `usage` for clap's help and usage errors; `process_stdout` and `process_stderr` for the bytes of a remote process |
| [update/](../crates/kleya-cli/src/update/mod.rs) | Multi-binary update, release verification (`blake3.sum`, TLS 1.3 `X25519MLKEM768`), and atomic binary replacement |
| `exit_code.rs` | `code_for(&Error) -> i32` |
| `logging.rs` | `tracing-subscriber` init (text vs. JSON layer) |
| `tests/` | `cli_smoke.rs`, `config_roundtrip.rs`, `help.rs`, `build_revision.rs`, `unified_cli.rs` |

`main.rs` stays tiny on purpose — everything testable lives in `dispatch.rs` or below, so `main` is glue you can read at a glance.

---

## Compile-time invariants

In [`kleya-core/src/limits.rs`](../crates/kleya-core/src/limits.rs):

```rust
const _: () = assert!(LAUNCH_POLL_INTERVAL_SECONDS <= LAUNCH_WAIT_SECONDS_MAX);
const _: () = assert!(SSH_PROBE_INTERVAL_SECONDS <= SSH_PROBE_TIMEOUT_SECONDS);
const _: () = assert!(AWS_RETRY_BACKOFF_BASE_MS <= AWS_RETRY_BACKOFF_CAP_MS);
const _: () = assert!(USER_DATA_GZIP_BYTES_MAX <= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(USER_DATA_BASE64_BYTES_MAX >= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(TAG_KEY_BYTES_MAX > 0 && TAG_VALUE_BYTES_MAX > 0);
const _: () = assert!(HEX_DIGEST_BYTES == 64);
const _: () = assert!(CAPABILITY_NAME_BYTES_MAX == 32 && PLUGIN_NAME_BYTES_MAX == 32);
const _: () = assert!(IPC_FRAME_BYTES_MAX == 65_536);
const _: () = assert!(STREAM_COPY_BUF_BYTES == 262_144);
const _: () = assert!(STREAM_CLAIM_TTL_SECONDS > 0 && ENROLL_HELPER_TIMEOUT_SECONDS > 0);
const _: () = assert!(UNAUTHENTICATED_RECEIVE_WINDOW_BYTES == 65_536);
const _: () = assert!(ROUTE_KEY_READ_TIMEOUT_SECONDS < SESSION_AUTH_TIMEOUT_SECONDS);
const _: () = assert!(ACCEPT_RETRY_DELAY_MIN_MS <= ACCEPT_RETRY_DELAY_MAX_MS);
const _: () = assert!(REMOTE_REASON_CHARS_MAX * 4 < IPC_FRAME_BYTES_MAX);
```

Anyone tweaking a limit that breaks these relationships sees a compile error, not a runtime surprise.

---

## Logging shape

[crates/kleya-cli/src/logging.rs](../crates/kleya-cli/src/logging.rs):

A valid `RUST_LOG` filter wins. Otherwise the filter uses `kleya=info,warn`,
with debug for one verbosity flag and trace for two or more. JSON mode selects the JSON formatter.
Both text and JSON formatters write to stderr, suppress the target and use no color. The environment filter affects diagnostics only.
`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced` and `kleya-node-aws` all log through `kleya_core::display_text::EscapedWriter`, so an event is always one line and contains no control characters, whichever crate or host the text came from. An event that cannot be written is dropped. Each `main` first calls `escape_panics`, so the message of a panic, which can quote received text, is one escaped line too.
See [terminal design](design-guidelines.md) for output rules and
[development guidelines](development-guidelines.md) for contributor obligations.

## Assumptions and open questions

**Assumptions**

- The CLI and daemons target Linux and macOS (`{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin`). Only the Credential Manager helper runs natively on Windows, invoked from Linux under WSL.
- `tracing-subscriber` passes each formatted event to its writer in one call that ends in a line feed. If a later version splits events, the output stays safe but shows extra escapes or line breaks, and the tests of `logging.rs` fail.
- `serde_json` puts raw control and bidirectional characters only inside strings, apart from the line feeds of pretty printing, so escaping a finished document keeps it valid JSON. The tests of `output.rs` check this.
- clap's `Error::render()` gives help and errors without styling. If that changes, the output stays safe and the tests of `help.rs` fail.
- A current-thread Tokio runtime is sufficient for short-lived `kleya` CLI invocations; background daemons isolate blocking work from async I/O loops.
- New Tier 1 capabilities (`kleya-<cap>d`) follow the `kleya-ipc` `v1` bus contract, and new Tier 2 compute providers (`kleya-node-<provider>`) follow `node-provider/v1` without modifying `kleya-core`, `kleyad`, or `kleya-cli`.

**Decisions**

- *Hexagonal layering enforced by crate boundaries, not module names alone.* **The compiler refuses to import cloud provisioning SDKs or `iroh` from `kleya-core` or `kleya-cli` because those dependencies are absent from their `Cargo.toml` manifests.** This is a stronger guarantee than a clippy lint.
- *Per-binary DI sites and two-tier plugins.* **Each executable crate wires only the adapters required by its role; long-running capabilities use `kleya-ipc` (`AF_UNIX`) while short-lived cloud/auth/enrollment providers use stdio JSON-RPC plugins.** Keeps `iroh` isolated in `kleyad`, cloud compute SDKs isolated in `kleya-node-<provider>`, workload decryption isolated in `kleya-enroll-<provider>`, PTY/job execution isolated in `kleya-noded`, and NFSv3/S3 isolated in `kleya-spaced`.
- *Asset ownership.* **Isolated the embedded files in `kleya-bootstrap-assets`.** Keeps templates and helper scripts self-contained with zero workspace dependencies.
- *Escaping in `kleya-core`, printing in `kleya-cli`.* **The rule has no I/O and is shared.** The daemons and `kleya-node-aws` write to the same terminals and logs.
- *Runtime.* **Selected a current-thread executor for `kleya` CLI.** CLI waits yield to Tokio while the signal listener remains active.

**Open questions**

- (None at this stage.)

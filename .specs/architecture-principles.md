# Architecture Principles

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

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
│   │   ├── src/sources.rs           # SessionSource / SessionSources bindings
│   │   ├── src/forward.rs           # typed forwards and sync paths
│   │   ├── src/remote.rs            # RemoteMachine, RemoteJob, EnrollmentProvider, wire bounds
│   │   ├── src/parsed_config.rs     # validated config view
│   │   ├── src/json_envelope.rs     # versioned list output
│   │   ├── src/model/               # InstanceId, KeyName, Region, TemplateSpec, …
│   │   ├── src/ports/               # CloudCompute, KeyStore, Clock, IdGen
│   │   ├── src/commands/            # LaunchService, ConnectService, ServiceLaunch, …
│   │   ├── src/bootstrap/           # pure render + encode for SSH and service user-data
│   │   ├── src/test_support/        # InMemoryCompute, InMemoryKeyStore (feature-gated)
│   │   └── src/util.rs              # wait_or_cancel — shared async helper
│   ├── kleya-aws/                   # CloudCompute + EnrollmentProvider impls on AWS SDKs
│   │   ├── src/client.rs            # shared SDK loader and EC2 test wrapper
│   │   ├── src/ec2.rs               # CloudCompute impl (+ src/ec2/service.rs)
│   │   ├── src/enrollment.rs        # KMS, IAM, STS and IMDSv2 enrollment delivery
│   │   ├── src/session.rs           # AWS SSO and STS session verification helpers
│   │   ├── src/mapping.rs           # SDK ↔ core type mapping
│   │   ├── src/error.rs             # AwsError → kleya_core::Error
│   │   └── tests/floci/             # Floci-backed integration tests
│   ├── kleya-cli/                   # the `kleya` binary
│   │   ├── build.rs                 # embeds KLEYA_REVISION and KLEYA_TARGET
│   │   ├── src/main.rs              # ~50 lines: parse → daemon fd scrub → runtime → dispatch
│   │   ├── src/clap_args.rs         # clap derive types only
│   │   ├── src/config_loader.rs     # multi-format loader
│   │   ├── src/dispatch.rs          # match Cmd { ... } orchestration
│   │   ├── src/attachment.rs        # preview, sync and exec
│   │   ├── src/remote/              # iroh service, local daemon, pairing, execution, copy
│   │   ├── src/update/              # self-update and release verification
│   │   ├── src/session.rs           # session provider and remote helper protocol
│   │   ├── src/ssh_probe.rs         # probe_ssh_ready + wait_cloud_init
│   │   ├── src/key_store_fs.rs      # filesystem KeyStore impl
│   │   ├── src/exit_code.rs         # Error → i32
│   │   └── src/logging.rs           # tracing-subscriber setup
│   └── kleya-bootstrap-assets/      # embeds bootstrap templates and helpers
│       ├── src/lib.rs
│       └── assets/
│           ├── setup_devbox.sh.j2
│           ├── ghostty.terminfo
│           ├── session.py
│           ├── service.sh
│           └── install_service.sh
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

The kleya-cli package builds the `kleya` executable. The dist configuration selects three target triples (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`) and a shell installer.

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
                 │  enrollment / session ─ kms, iam, sts, imds  │
                 │  FsKeyStore ─ std::fs + ssh-key + md-5       │
                 │       (in kleya-aws, kleya-cli)              │
                 └──────────────────────────────────────────────┘
```

- **Drivers** (top): the CLI parses input, builds adapter instances, and hands them to domain services. Dispatch also selects the AWS profile. The CLI owns confirmation, provider calls for session grants, file transfer and process replacement.
- **Domain** orchestrates port calls. It uses Tokio timers and reads the optional bootstrap file. AWS SDK calls and process replacement stay outside core.
- **Adapters** (bottom): own provider and key-store I/O. `AwsEc2`, `enrollment` and `session` cover EC2, SSM, KMS, IAM, STS and IMDSv2 calls; `FsKeyStore` covers the local SSH key directory. SDK errors translate to `kleya_core::Error::Adapter`. The key store returns core errors directly.

The split is testable: command-level integration tests in `kleya-core/tests/` exercise the domain against `InMemoryCompute` + `InMemoryKeyStore` with no AWS dependency.

---

## Runtime model

- **Async runtime.** `main.rs` parses argv first, closes inherited descriptors above stderr when entering `daemon serve`, and constructs a single-threaded Tokio runtime explicitly via `tokio::runtime::Builder::new_current_thread().enable_all().build()`. Readiness, bootstrap and rsync use Tokio. File reads for configuration and keys, prompts and session setup subprocesses can block the executor.
- **Cancellation.** Main shares a token with instance and TCP polling through wait_or_cancel. Bootstrap SSH uses a separate select against the same token and an overall timeout.
- Instance polling bounds elapsed time and attempts. The SSH probe checks elapsed time before each attempt. Template and instance listing consume SDK paginators.
- **Process replacement on `connect`.** Only SSH attachment replaces Kleya with ssh. The CLI's `Cmd::Connect` arm and the `--connect` post-launch path on SSH targets use `std::os::unix::process::CommandExt::exec()` to replace kleya with ssh; Ctrl-C from then on goes to ssh, not kleya, and ssh's exit code becomes kleya's exit code. For service attachment Kleya owns the transport and terminal until exit. During service operation, blocking process and filesystem work stays off the current-thread I/O loop.

The Linux executable enters `kleya service` without loading operator configuration or provisioning clients. Only the selected enrollment adapter may initialize a workload client for protected delivery. A systemd unit starts it after cloud-final and network readiness, enables it across boots and restarts it on failure. Core owns validation and operation ordering. The CLI owns iroh, process supervision and terminal handling. Run as the development user with no added privileges. Jobs share that user's files, permissions, network access and trust boundary, including any existing sudo or instance-role access. There is no OCI runtime or sandbox.

The CLI starts a per-user daemon on demand to own the durable iroh endpoint. Only one invocation may use the controller at a time. A second invocation reports busy. With `KLEYA_NO_DAEMON=1`, a single invocation can own the endpoint when the daemon is stopped. When the state directory is too long for the platform's Unix socket address, warn once on stderr and use that same direct mode. The remote service waits and retries while the controller is offline.

The daemon accepts same-user clients over private Unix sockets, without inheriting operator credentials. At startup it closes every inherited descriptor above standard error before opening its own. The CLI verifies provider context and retains responsibility for enrollment and foreground I/O. Reuse requires the current paired record with `service_pqc` and `pairing_key` and matching endpoint IDs, scope, instance and launch nonce. Before reuse the daemon repeats `Park` and requires `Parked` within three seconds, closing a silent session and waiting for a new dial.

For an invocation that has work, the daemon does not hold the invocation back for `Parked`: the invocation's readiness check and first start follow the probe at once, and a session that stays silent answers them with a local `Stale` frame. The invocation then offers the same operation ID once more on the session the service dials next, and only if that session names the same service run. Otherwise it reports the outcome as unknown, unless it had no operation to start or the operation is a file fetch, which changes nothing on the box (see [12-remote-service.md](12-remote-service.md#file-copy)). A session that is alive but answers later than three seconds is closed in the same way. Its service may already hold the start, so a service begins an operation, and from then on refuses its ID, only when the first stream that the controller sends for it arrives: the machine document, the job document, or a program's input stream. The controller sends that stream only after it has read the readiness reply on the same session. A service therefore opens a program's output streams, waits for its input stream and only then starts the program, under a PTY as well. A start left on a session the daemon gave up has begun nothing and is accepted on the next session. A terminal adapter request carries no stream and begins when it is read, so after a silent session the service refuses its repeat and the invocation reports the outcome as unknown. For an invocation without work, the daemon waits for `Parked` before it hands the session over.

While no invocation wants them, the daemon holds incoming dials unanswered, at most 256 and none past the service's six-second dial bound, and drops the rest without a reply. Nothing about a held dial is authenticated, so the daemon knows each only by its source: the endpoint ID a relay vouches for, a directly connected IPv4 address, or a directly connected IPv6 /48. A direct dial counts only once its sender has returned a QUIC Retry token, which shows that it receives at that address. When more than 256 dials are held, the source holding the most loses its oldest, so services that share one address keep 256 held dials between them divided by the number of sources dialing.

An invocation without a reusable session greets up to 64 held dials at once, each bounded by the ten-second hello timeout, and takes the first that matches its record. For a paired record, greet a relayed dial from the recorded service before any other, in place of another greeting if all are busy, and never greet a relayed dial from another endpoint ID. Otherwise greet a source with fewer than 16 greetings before one with more, then a source none of whose greetings in this invocation has run two seconds before one that has stalled so, then the source whose greetings have held places for the least time. Within one source greet the oldest dial that has not yet seen 64 newer ones arrive from it, then the newest of the rest. When every greeting is busy and a dial waits whose source has fewer than 16 greetings, cancel a greeting of a source that has more than 16, or of a source that has stalled if the waiting dial's source has not. Failing that, cancel a greeting that has had two seconds if it is from the waiting dial's own source, or from a source with more greetings that has held places for at least as long. A source that stalls thus cannot end the slow greeting of one that does not. Of the greetings that may be cancelled, take the one whose source has held places longest, then the oldest.

Begin at most 256 greetings at once in one invocation and one every 16 ms after that. When that pace allows only one more greeting to begin, take the sources in that order for as long as each has a place for its dial, and give the greeting to the one among them that began a greeting longest ago. Sources whose greetings end at once thus delay a dial that has a place by 16 ms each and cannot take every turn. While the first source in that order waits for a place, greet no other dial and end no greeting, so that the greeting it waits for is still there when it may be cancelled. However fast other sources dial, they delay a dial's greeting by at most two seconds, and not at all once each has stalled or while three or fewer of them hold the greetings, unless about 32 or more sources a second that have not yet stalled each send a dial that does. Within its own source a dial waits at most two seconds unless 64 newer dials arrive from that source first. Not defended: a peer that shares the service's address or relay identity, one on the network path, a relay that misreports identities, and, for an unpaired record or a direct dial, a peer with enough distinct addresses or relay identities to supply those sources. After completed work the daemon requests `Park` and caches only sessions acknowledging `Parked`. Reset readiness and the per-invocation operation limit while retaining replay protection. Drop interrupted sessions without retrying work.

Keep at most 16 idle sessions and exit after 15 minutes of inactivity. `kleya daemon status` reports stopped, running with a connection count, busy, or disabled by an overlong socket path. `kleya daemon stop` closes idle sessions and refuses during an active invocation. A process that closes its endpoint waits at most three seconds for the transport to drain closed connections.

---

## Module-level conventions in `kleya-core`

| Module | Role |
|---|---|
| `error` | One `Error` enum; `Result<T, E = Error>` alias; `adapter(provider, source)` constructor |
| `limits` | Shared bounds, SDK timing constants and compile-time assertions. Session-specific limits reside in the CLI. |
| `config` | `serde(deny_unknown_fields)` structs + `Config::validate()` |
| `credentials` and `forward` | Preset selection, SSH option validation, endpoint normalization and transfer paths |
| `sources` | `Provider`, `SessionSource`, `SessionSources` and duplicate-free source map validation |
| `remote` | `RemoteMachine`, `RemoteJob`, `TerminalAdapter`, `Enrollment`, `Delivery`, `EnrollmentProvider` and wire frame/document bounds |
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
| `ec2` (`ec2/service`) | `AwsEc2` struct + `CloudCompute` impl + `build_request_launch_template_data` + closed-ingress service security group and `ServiceLaunch` provisioning |
| `enrollment` | KMS envelope sealing/decryption, IAM instance-profile and KMS preflight, STS 12-digit account check and IMDSv2 workload identity |
| `session` | AWS SSO token and STS caller-identity verification helpers |
| `mapping` | `map_instance(&aws_sdk_ec2::types::Instance) -> Option<Instance>` |
| `error` | `AwsError` enum + `From<AwsError> for kleya_core::Error` |
| `tests/floci/` | Floci-backed integration tests gated by the presence of `KLEYA_TEST_FLOCI` |

Dispatch constructs AwsEc2 from EC2 and SSM clients and the selected region.

---

## Module-level conventions in `kleya-cli`

| Module | Role |
|---|---|
| `build.rs` | Embeds `KLEYA_REVISION` (commit or dirty digest) and `KLEYA_TARGET` at compile time |
| `main.rs` | Argv parse, `daemon serve` inherited-fd scrub, single-thread Tokio runtime builder, tracing init, SIGINT handler, dispatch entry, exit-code translation (~50 lines) |
| `clap_args.rs` | `clap::Parser` / `clap::Subcommand` derive types only — no logic |
| `config_loader.rs` | Multi-format config load + path resolution |
| `dispatch.rs` | `run(cli, cancel)` → `match cli.command { ... }`; builds services and adapters |
| [attachment.rs](../crates/kleya-cli/src/attachment.rs) | Merge session and forwarding options, preview, prepare grants, sync, check and exec |
| [remote/](../crates/kleya-cli/src/remote/mod.rs) | Remote iroh service, local connection daemon, post-quantum pairing, machine/job execution, copy and service update |
| [update/](../crates/kleya-cli/src/update/mod.rs) | CLI self-update, release verification (`blake3.sum`, TLS 1.3 `X25519MLKEM768`) and atomic binary replacement |
| [session.rs](../crates/kleya-cli/src/session.rs) | Destination consent, provider calls, remote setup and cleanup |
| `ssh_probe.rs` | TCP-22 probe and `cloud-init status --wait` runner |
| `key_store_fs.rs` | `FsKeyStore: KeyStore` impl |
| `exit_code.rs` | `code_for(&Error) -> i32` |
| `logging.rs` | `tracing-subscriber` init (text vs. JSON layer) |
| `tests/` | `cli_smoke.rs`, `config_roundtrip.rs`, `key_store_fs.rs`, `help.rs`, `streams.rs`, `build_revision.rs`, `daemon_descriptors.rs`, `service_controller.rs`, `service_recovery.rs`, `wire_bench.rs` |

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

- *Hexagonal layering enforced by crate boundaries, not module names alone.* **The compiler refuses to import `aws_sdk_ec2` from `kleya-core` because the dependency isn't in `kleya-core/Cargo.toml`.** This is a stronger guarantee than a clippy lint.
- *`kleya-cli` is the only DI site.* **All `Arc<dyn CloudCompute>` and `Arc<dyn KeyStore>` constructions happen in `dispatch::run` / `dispatch::run_with`.** Tests use `run_with` to inject in-memory fakes; production uses `run` which builds the AWS-backed adapters.
- *Asset ownership.* **Isolated the embedded files in one crate.** Core supplies the shared render inputs for both CLI paths.
- *Runtime.* **Selected a current-thread executor.** CLI waits yield to Tokio while the signal listener remains active.
- *Process ownership.* **Kept exec for SSH and supervised service attachment in the CLI.** The controller must remain available while streaming.

**Open questions**

- (None at this stage.)

# Change: Unify human and agent interface in `kleya` CLI with pluggable auth and compute providers

**Status:** Merged · **Merged:** 2026-12-21 · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Consolidate all human and coding-agent commands into the single `kleya` executable (`kleya node`, `kleya space`, `kleya cap`, `kleya daemon`, `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate`, `kleya update`), drop legacy SSH and EC2 launch-template support as part of the Nodes clean break, and strip `iroh`, cloud compute SDKs (`aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`), `space-nfs`, `redb`, and `aws-sdk-s3` out of `kleya-cli`. `kleya` links only lightweight operator auth (`kleya-auth-aws` — 120 LOC of AWS SSO + STS verification — plus built-in tool/keychain adapters and pluggable `kleya-auth-<name>` binaries), delegates network transport to `kleyad` over the `0600` Unix-socket capability bus (`v1`), delegates compute provisioning to out-of-process stdio JSON-RPC plugins (`kleya-node-<provider>`), and delegates Spaces storage to `kleya-spaced`.

---

## Motivation

Shipping separate CLIs (`kleya` and `kleya-space`) splits operator workflows and forces cross-capability operations to shell out across executables. Meanwhile, embedding `iroh`, giant `aws-sdk-ec2` provisioning code, and legacy SSH/template plumbing inside `kleya-cli` bloats the CLI binary, couples every user to AWS compute SDKs even when running bare-metal Nodes or Spaces-only workflows, and blocks third-party compute providers.

Keeping `kleya` as a thin interactive orchestrator that owns operator auth/consent (`kleya-auth-aws` + `kleya-auth-<name>` plugins), calls `kleyad.sock` for mesh transport, spawns `kleya-node-<provider>` over stdio JSON-RPC (`node-provider/v1`) for cloud provisioning, and drops legacy SSH/template baggage shrinks the CLI dramatically while giving humans and agents one unified verb tree.

This spec builds directly on [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and pairs with [Nodes (`kleya-noded` and `node-provider/v1`)](2026-12-21-pluggable_nodes_service.md) and [Spaces (`kleya-spaced`)](2026-12-17-kleya_space.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`02-cli-surface.md`](../../02-cli-surface.md) | Update `Responsibilities`, `Global flags`, `Subcommands`, `Output conventions`, `SIGINT handling`, and `Assumptions and open questions` for unified `kleya node` (including `node provider`), `kleya space`, `kleya cap`, `kleya daemon`, multi-binary `kleya update`, and removal of legacy `--ssh` and `kleya template` |
| [`03-configuration.md`](../../03-configuration.md) | Replace legacy SSH/template config in `Canonical schema`, `Built-in defaults`, `Validation`, and `Template consumers` with `default_provider`, `[capabilities]`, `[credentials]` (`SessionSources`), and opaque `[providers.<name>]` plugin tables |
| [`07-error-model.md`](../../07-error-model.md) | Update `Exit-code mapping` and `Adapter boundary` to add exit code `75` (`LeaseFenced`), add `PluginFailed` / capability-bus mappings, and remove legacy SSH/template/keypair error variants |
| [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md) | Update `Responsibilities`, `Session provider contract`, and `Profile and region resolution` for `kleya-auth-aws` (SSO + STS only), generalized `kleya-auth-<name>` plugins in `bin_dir`, and removal of SSH `SendEnv`/`kleya-session` coupling |
| [`canonical-types.schema.json`](../../canonical-types.schema.json) | Replace `Config` (removing legacy `ssh`/`keys`/`templates`/`defaults`/`bootstrap` in favor of `default_provider`, `capabilities`, `credentials`, `providers`), add `CapabilitiesCfg`, add `75` to `ExitCode`, and update `Error` (`LeaseFenced`, `PluginFailed`, removing SSH-only variants) |
| Adds `.specs/cli/README.md` | Package spec index with `Read first` pointer to global `.specs/` guidelines |
| Adds `.specs/cli/specs/00-overview.md` | Problem, goals, non-goals, thin-CLI architecture, and scope summary for `kleya` |
| Adds `.specs/cli/specs/01-command-tree.md` | Full command tree (`node`, `space`, `cap`, `daemon`, `launch`, `list`, `connect`, `terminate`, `update`), stream rules, and zero-provider bypass rules |
| Adds `.specs/cli/specs/02-capability-lifecycle.md` | `kleya cap` and `kleya node provider` enable/disable/list/update, trusted `bin_dir` plugin verification, and multi-binary `kleya update` coordination |
| Adds `.specs/cli/specs/03-provisioning-and-orchestration.md` | Out-of-process `node-provider/v1` launch/list/terminate orchestration, single-pass `kleya launch --space`, Space lease cleanup on `kleya terminate`, and interactive keyring/grant delivery |
| Adds `.specs/cli/specs/canonical-types.schema.json` | JSON Schema (Draft 2020-12) for CLI capability/plugin inventory, multi-binary update plans, and structured `--json` envelopes |

---

## Proposed changes

### `.specs/02-cli-surface.md` → Responsibilities (Modify)

Replace the opening paragraph (`Operator commands load and validate local configuration...`):

> `kleya` is the unified human and agent CLI across Core (`kleyad`), Nodes (`kleya-noded` and `kleya-node-<provider>` compute plugins), Spaces (`kleya-spaced`), and future pluggable capabilities. Cloud compute provisioning commands dispatch to the selected `kleya-node-<provider>` plugin over stdio JSON-RPC (`node-provider/v1`); `kleya daemon`, `kleya cap` (local), `kleya space` (without `--node`), enrolled bare-metal/macOS `kleya node` commands, and `kleya update` require no cloud compute provider plugin or cloud credentials. `kleya` links only lightweight operator session auth (`kleya-auth-aws` for AWS SSO + STS, plus tool/keychain adapters and `kleya-auth-<name>` plugins) and zero `iroh`, EC2/SSM/IAM/KMS, NFS, `redb`, or S3 crates. Foreground Node and Space `exec`/`harness` commands pass through child exit status separately from core errors. See [`cli/specs/01-command-tree.md`](cli/specs/01-command-tree.md).

### `.specs/02-cli-surface.md` → Global flags (Modify)

Update global flags and `### Service and update environment variables` to reflect pluggable providers and removal of legacy SSH and direct `iroh` execution:

> - Replace `--provider` (`Only aws parses`) with `--provider <name>` (`KLEYA_PROVIDER`, `PluginName` selecting any installed `kleya-node-<name>` plugin). Move `--region` and `--profile` to optional pass-through provider context forwarded to the active compute plugin (never hardcoded to AWS inside `kleya-core`).
> - Update `--expected-account` / `KLEYA_EXPECTED_ACCOUNT` to pin the verified provider scope across child `kleya node harness --pty` spawns.
> - Remove `KLEYA_NO_DAEMON`: `kleya` links zero `iroh` and always routes mesh operations through `kleyad.sock` (auto-starting `kleyad` on demand and falling back to `/tmp/kleya-<uid>/` when `$HOME` paths exceed `SUN_LEN`).
> - Update `KLEYA_NO_COMPRESSION`, `KLEYA_ALLOW_REVISION_MISMATCH`, and `KLEYA_UPDATE_API_URL` scopes from `kleya remote` to `kleya node` and `kleya cap`. Provider-specific environment variables (such as AWS KMS enrollment ARNs or initial AL2023 bootstrap URLs) are documented and read exclusively by `kleya-node-aws`.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Replace the top-level synopsis block and drop the legacy `kleya service`, `kleya launch --ssh`, `kleya connect` SSH options (`--print`, `--no-tmux`, `--tmux-session`, `-L`, `-R`, `--forward-path`), and `kleya template` sections, introducing `kleya node` (including `kleya node provider`), `kleya space`, and `kleya cap`:

> ```text
> kleya daemon [status | stop | fingerprint]
> kleya cap [list | enable <cap> | disable <cap> | update [<cap>]] [--node HANDLE]
> kleya launch [--provider NAME] [--name NAME] [--instance-type TYPE] [--market spot|on-demand]
>              [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap] [--enrollment secret|fingerprint]
>              [--machine FILE] [--remote-job FILE] [--space SPACE --ws WS] [--connect]
> kleya list [--provider NAME] [--json]
> kleya connect HANDLE [--provider NAME]
> kleya terminate HANDLE [--provider NAME] [--yes]
> kleya node provider [list | enable <provider> | disable <provider> | update [<provider>]]
> kleya node <configure|apply|exec|harness|terminal|copy|enroll|update|revoke> HANDLE ...
> kleya space <init|mount|unmount|status|ws|attach|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|daemon> ...
> kleya update [--check] [--yes|-y] [--version <V>] [--pre]
> kleya config <show | path>
> kleya completions <shell>
> ```
>
> `kleya node` replaces `kleya remote` as the Nodes capability subcommand namespace, and `kleya node provider` manages out-of-process `kleya-node-<provider>` compute provider plugins locally. `kleya space` manages Spaces locally or across paired Nodes via `kleyad` and `kleya-spaced`. `kleya cap` lists, installs, enables, disables, or updates Tier 1 capability binaries locally or on a paired Node. `kleya update` replaces `kleya`, stages or replaces `kleyad` (when idle), and updates installed local capability and plugin binaries (`kleya-spaced`, `kleya-noded`, `kleya-node-*`, `kleya-auth-*`) verified against the release's `blake3.sum` without killing active `kleya-spaced` mounts. Legacy `--ssh` launch/connect flags and `kleya template` are removed.

### `.specs/02-cli-surface.md` → Output conventions (Add)

Append:

> All structured `--json` subcommands emit versioned `{ "version": "1", ... }` JSON envelopes on stdout while writing prompts, consent summaries, progress, and `tracing` diagnostics exclusively to stderr. `kleya list --json` emits `ProviderNode` items; `kleya cap list --json` and `kleya node provider list --json` emit `CliEnvelope` list items; and `kleya space status --json`, `kleya space ws list --json`, and `kleya space verify-commit --json` emit `CliEnvelope` records.

### `.specs/02-cli-surface.md` → SIGINT handling (Modify)

Replace the SSH probe and `wait_cloud_init_cancellable` bullets with:

> SIGINT cancels active `node-provider/v1` child RPCs (sending a `cancel` request before closing stdin), `kleyad.sock` bus requests, `kleya-spaced` IPC calls, Node operations, and Space `exec` invocations cleanly without leaving orphaned temporary files or leaked root key material.

### `.specs/02-cli-surface.md` → Assumptions and open questions (Modify)

Remove the local `ssh` executable assumption and the `--name flag on template update` decision (legacy SSH and templates are removed).

### `.specs/03-configuration.md` → Canonical schema (Modify)

Replace the legacy `[defaults]`, `[bootstrap]`, `[ssh]`, `[keys]`, and `[[templates]]` schema with provider-neutral configuration backed by `[capabilities]`, `[credentials]` (`SessionSources`), and opaque `[providers.<name>]` plugin tables:

> ```toml
> # Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
> # Omit when using only bare-metal/macOS Nodes or Spaces without cloud compute.
> default_provider = "aws"
>
> [capabilities]
> enabled = ["nodes", "spaces"]
> auto_install = false
> bin_dir = "~/.local/bin"
>
> [credentials]
> # Same SessionSources schema (preset -> { provider, selector, identity }),
> # shared across built-in auth providers (`kleya-auth-aws`, `gh`, `gcloud`, `az`, `op`, keychains)
> # and pluggable `kleya-auth-<name>` binaries in `capabilities.bin_dir`.
> aws = { provider = "aws-sso", selector = "dev-readonly", identity = "111122223333/Developer" }
> github = { provider = "gh", selector = "github.com", identity = "alice" }
>
> [providers.aws]
> # Opaque plugin-owned table forwarded verbatim to `kleya-node-aws` (`node-provider/v1`),
> # validated strictly by the plugin itself.
> region = "eu-west-1"
> profile = "default"
> instance_type = "m8g.xlarge"
> market = "spot"
> spot_type = "one-time"
> ami_alias = "amazon-linux-2023-arm64"
> install_ghostty_terminfo = true
> ```
>
> Top-level `kleya-core::config::Config` enforces `#[serde(deny_unknown_fields)]` on `default_provider`, `capabilities`, `credentials`, and `providers`, while keeping each `[providers.<name>]` entry an opaque map validated by `kleya-node-<name>` so adding Hetzner, GCP, or Docker compute providers never requires modifying `kleya-core`.

### `.specs/03-configuration.md` → Built-in defaults (Modify)

Replace the legacy SSH/AWS defaults table with the modular defaults table:

> | Path | Default | Notes |
> |---|---|---|
> | `default_provider` | `None` | Optional default `kleya-node-<name>` plugin for `launch` / `list` / `terminate` |
> | `capabilities.enabled` | `["nodes"]` | Default Tier 1 capabilities enabled on newly provisioned cloud Nodes; `spaces` activates on `kleya cap enable spaces` or `--space` |
> | `capabilities.auto_install` | `false` | Require explicit `kleya cap enable <cap>` or `kleya node provider enable <p>` before downloading binaries |
> | `capabilities.bin_dir` | directory of `current_exe` (fallback `~/.local/bin`) | Trusted search directory for `kleyad`, `kleya-<cap>d`, `kleya-node-<p>`, and `kleya-auth-<p>` binaries |
> | `credentials` | `{}` | Optional `SessionSources` bindings shared across operator auth commands |
> | `providers` | `{}` | Per-plugin configuration tables validated by each `kleya-node-<name>` plugin |

### `.specs/03-configuration.md` → Validation (Modify)

Replace the AWS-specific region/key/template validation list with validation of `default_provider` (`PluginName`), `capabilities` (`CapabilityName` entries, non-empty `bin_dir`), `credentials` (`SessionSources`), and `providers` keys (`PluginName`); per-provider settings inside `[providers.<name>]` are validated by `kleya-node-<name>` at plugin invocation.

### `.specs/03-configuration.md` → Template consumers (Modify)

Replace the legacy template-consumer prose with a brief statement that `providers.<name>` tables pass verbatim into `kleya-node-<name>` (`node-provider/v1`), and `credentials` passes into `kleya`'s session provider pipeline.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Update the exit-code table and explanatory paragraphs to add `75` (`LeaseFenced`), map `PluginFailed` to `70` (provider plugin failure) or `74` (spawn/protocol I/O), and remove legacy SSH/template/keypair variants (`SshNotReady`, `KeyMismatch`, `KeyOrphaned`, `KeyFileMode`, `UnsupportedKeyAlgorithm`, `TemplateNotFound`, `TemplateNotFoundById`, `NoPublicDns`, `InvalidTmuxSession`, `UnknownAmiAlias`):

> | Status | Core variants | Interpretation |
> |---|---|---|
> | 0 | None | Dispatch returned successfully |
> | 1 | PayloadTooLarge | Input or bootstrap payload exceeded a bound |
> | 2 | ConfigInvalid | Configuration, flag, document, or disabled-capability validation failed |
> | 3 | NodeNotFound | Requested Node or resource absent |
> | 4 | AmbiguousHandle | Multiple Nodes matched the handle |
> | 6 | LaunchWaitTimeout | Node did not reach Running within the wait budget |
> | 8 | BootstrapFailed | Node readiness check failed or exceeded its 900-second budget |
> | 9 | UnmanagedNode | Target Node lacks required Kleya management ownership |
> | 10 | UserAborted | Confirmation or interactive consent declined |
> | 70 | Adapter, PluginFailed | Compute or auth provider plugin returned a provider error |
> | 74 | Io | Local I/O, IPC version mismatch, unreachable `kleyad.sock`, or plugin spawn/protocol failure |
> | 75 | LeaseFenced | Active Space workspace lease was superseded by a higher `epoch` (`412 Precondition Failed`) or exceeded `LEASE_STRICT_GRACE_SECONDS`; local edits were quarantined if dirty and the supervised child was stopped |
> | 130 | Cancelled | A cancellable wait observed SIGINT |
>
> Missing or disabled capability or provider binaries (`kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-<provider>`) return `ConfigInvalid` (2) with the exact `kleya cap enable <cap>` or `kleya node provider enable <provider>` remediation command.

### `.specs/07-error-model.md` → Adapter boundary (Modify)

Replace the `AwsError` paragraph with a statement that out-of-process `node-provider/v1` plugins return structured `NodeProviderResponse::Error { code, message }` frames translated into `Error::PluginFailed` (`70`) or matching typed domain errors (`NodeNotFound`, `ConfigInvalid`, `LaunchWaitTimeout`).

### `.specs/11-credentials-and-sso.md` → Responsibilities (Modify)

Replace the SSH `env-only`/`env-file` and `kleya-aws/src/client.rs` bullets with:

> `kleya` CLI is the sole process permitted to unlock operator native keyrings (`KeyEnvelope` in macOS Keychain, Windows Credential Manager, or 1Password) and prompt for interactive `stderr` consent during session credential issuance. Headless daemons (`kleyad`, `kleya-noded`, `kleya-spaced`) never read operator keychains or ambient cloud provisioning credentials directly; they receive only scoped, expiring, memory-only grants minted by `kleya` over owner-only `0600` Unix sockets or authenticated `kleya/core/1` sessions. Provisioning credentials stay isolated inside the invoked `kleya-node-<provider>` plugin; `kleya` links only the lightweight `kleya-auth-aws` crate (`aws-sso` + STS `GetCallerIdentity`, zero EC2/SSM/IAM/KMS) for operator session grants.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Replace the trailing SSH `SendEnv` / `~/.kleya-session/environment.json` paragraph and generalize `KLEYA_SESSION_PROVIDER` into per-provider `kleya-auth-<name>` plugins:

> In addition to the built-in session providers (`ssh-agent`, `gh`, `aws-sso` via `kleya-auth-aws`, `credsd`, `gcloud`, `az`, `op`, `macos-keychain`, `windows-credential-manager`), operators may install custom per-provider auth plugins named `kleya-auth-<name>` inside `capabilities.bin_dir` (verified for owner UID, non-group/world-writable mode, and non-symlink path) implementing the identical two-phase `describe PRESET` and `issue PRESET` stdio JSON protocol (`128 KiB` output cap, 30-second timeout). `KLEYA_SESSION_PROVIDER` remains supported as an explicit absolute-path override across all presets. Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons) rather than through legacy SSH `SendEnv` helpers.

### `.specs/11-credentials-and-sso.md` → Profile and region resolution (Modify)

Clarify that AWS profile, region, STS account verification, and KMS enrollment ARN checks for compute provisioning live exclusively inside `kleya-node-aws` (receiving optional `--region` / `--profile` context from `kleya`), while `kleya-auth-aws` isolates `aws-sso` session grants completely from provisioning profiles.

### `.specs/canonical-types.schema.json` → `$defs` (Modify)

Replace `$defs.Config` with the provider-neutral modular shape (`default_provider`, `capabilities`, `credentials`, `providers`), add `$defs.CapabilitiesCfg`, add `75` to `$defs.ExitCode.enum`, and update `$defs.Error` to add `LeaseFenced` and `PluginFailed` while removing legacy SSH/template/keypair error variants.

### `.specs/cli/README.md` (Add)

> # Kleya CLI (`kleya`) specifications
>
> **Read first:** Global CLI rules in [`../02-cli-surface.md`](../02-cli-surface.md), configuration in [`../03-configuration.md`](../03-configuration.md), error codes in [`../07-error-model.md`](../07-error-model.md), terminal conventions in [`../design-guidelines.md`](../design-guidelines.md), and credential consent in [`../11-credentials-and-sso.md`](../11-credentials-and-sso.md) apply across `kleya`.
>
> | Page | Topic |
> |---|---|
> | [`specs/00-overview.md`](specs/00-overview.md) | Purpose, thin-CLI architecture, dependency boundaries, and scope summary |
> | [`specs/01-command-tree.md`](specs/01-command-tree.md) | Complete `kleya` subcommand tree, stream discipline, and provider-free bypass guarantees |
> | [`specs/02-capability-lifecycle.md`](specs/02-capability-lifecycle.md) | `kleya cap` and `kleya node provider` install/enable/disable/update, trusted `bin_dir` checks, and multi-binary `kleya update` |
> | [`specs/03-provisioning-and-orchestration.md`](specs/03-provisioning-and-orchestration.md) | Out-of-process `node-provider/v1` provisioning, single-pass `--space` attach, and Space lease cleanup on terminate |
> | [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for CLI capability/plugin inventory, update plans, and `--json` envelopes |

### `.specs/cli/specs/00-overview.md` (Add)

> # CLI (`kleya`) — Design Overview
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli
>
> **Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../02-cli-surface.md`](../../02-cli-surface.md).
>
> `kleya` is the single human and coding-agent command-line interface across Kleya's modular daemon and plugin ecosystem. It parses arguments, validates global configuration, unlocks operator keyrings interactively, mints bounded session and Space grants (`kleya-auth-aws` + `kleya-auth-<name>` plugins), invokes out-of-process compute provider plugins (`kleya-node-<provider>`), and drives `kleyad`, `kleya-noded`, and `kleya-spaced` over versioned `0600` Unix sockets.
>
> ---
>
> ## Goals
>
> 1. Provide one coherent verb tree (`node`, `space`, `cap`, `daemon`, `launch`, `list`, `connect`, `terminate`, `update`) for both humans and coding-agent skills.
> 2. Keep `kleya` thin and fast to build and start: link only `kleya-auth-aws` (120 LOC SSO + STS) for AWS session auth, with zero `iroh`, zero `aws-sdk-ec2`/`ssm`/`iam`/`kms`, zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
> 3. Enforce strict privilege separation: only short-lived interactive `kleya` invocations unlock operator keychains or run `stderr` consent prompts; root keys zeroize before `kleya` exits.
> 4. Coordinate cross-capability workflows natively (`kleya launch --space`, `kleya terminate` Space lease release, `kleya node harness --space`) without coupling Spaces to compute provider plugins.
> 5. Support provider-free workflows (`kleya space ...`, `kleya daemon ...`, `kleya cap ...`, bare-metal/macOS Nodes) without installing any `kleya-node-<provider>` plugin or cloud configuration.
>
> ## Non-goals
>
> - Linking cloud compute provisioning SDKs (delegated to `kleya-node-<provider>` plugins).
> - Holding durable network connections or running background event loops (owned by `kleyad`).
> - Directly serving NFSv3 mounts or reading S3 buckets (owned by `kleya-spaced`).
> - Supporting legacy SSH provisioning, `kleya template`, or local SSH keypair management.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `kleyad` is installed beside `kleya` (or in `capabilities.bin_dir`) on operator workstations and auto-starts on demand when `kleya` needs mesh transport.
>
> **Decisions**
>
> - *One CLI binary over Tier 1 daemons and Tier 2 stdio plugins.* **Expose `kleya node`, `kleya space`, and `kleya cap` through one `kleya` executable while delegating transport to `kleyad`, compute provisioning to `kleya-node-<provider>`, and Spaces storage to `kleya-spaced`.** Gives humans and agents one discoverable CLI and native cross-capability orchestration without bloating `kleya` with cloud compute or networking SDKs.
> - *Keep `kleya-auth-aws` built in and generalize `kleya-auth-<name>` plugins.* **Link only the 120-line SSO/STS verifier in `kleya` alongside `gh`/`gcloud`/`az`/`op`/keychains while allowing custom per-provider `kleya-auth-<name>` binaries.** Preserves out-of-the-box session auth across SSH-free Nodes and Spaces while removing `aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, and `aws-sdk-kms` from `kleya`.
> - *Route Space S3 commands through `kleya-spaced`.* **Invoke `kleya-spaced` over local IPC (spawning a short-lived worker when unmounted) for `kleya space init`, `gc`, and `verify-commit`.** Keeps `aws-sdk-s3` and `redb` completely out of `kleya-cli`.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/cli/specs/01-command-tree.md` (Add)

> # 01 — Unified Command Tree and Stream Rules
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli
>
> Every operator and agent workflow enters through `kleya` ([`crates/kleya-cli/src/clap_args.rs`](../../../crates/kleya-cli/src/clap_args.rs)). Commands are partitioned by whether they require a compute provider plugin so Spaces-only and bare-metal workflows never fail on absent cloud plugins.
>
> ---
>
> ## Subcommand groups and dependency requirements
>
> | Group | Commands | Needs `kleya-node-<p>`? | Required daemon(s) |
> |---|---|---|---|
> | **Core daemon** | `kleya daemon status\|stop\|fingerprint` | No | Local `kleyad` |
> | **Capabilities (local)** | `kleya cap list\|enable\|disable\|update` | No | Local `kleyad` (for `list`) |
> | **Capabilities (remote)** | `kleya cap ... --node HANDLE` | Only if cloud lookup | Local `kleyad` + remote `kleyad` |
> | **Compute providers** | `kleya node provider list\|enable\|disable\|update` | No | None |
> | **Node lifecycle** | `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` | Yes (for cloud Nodes) | Local `kleyad` + remote `kleyad` + `kleya-noded` |
> | **Nodes execution** | `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update\|revoke` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |
> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |
> | **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE --ws WS` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-spaced` |
> | **Self-update** | `kleya update [--check] [--yes] [--version V] [--pre]` | No | None (stops idle `kleyad`) |
> | **Local helpers** | `kleya config show\|path`, `kleya completions <shell>` | No | None |
>
> ---
>
> ## Stream and JSON contract
>
> - Result payloads write exclusively to stdout; confirmation prompts, credential consent summaries, fingerprint instructions, and `tracing` logs write exclusively to stderr.
> - `--json` emits versioned `CliEnvelope` objects (`{ "version": "1", ... }`) matching [`canonical-types.schema.json`](canonical-types.schema.json) (with `items` for list commands and `data` for single-record commands).
> - `kleya node exec`, `kleya node harness`, and `kleya space exec` reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly.
> - `kleya space sign-commit` implements `ssh-keygen -Y <sign|verify|check-novalidate|find-principals>` as a thin client over `caps/spaces/<space>.sock`, emitting OpenSSH `SSHSIG` armor on stdout and diagnostics on stderr.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Operators installing `kleya` on remote Nodes also have `/usr/local/bin/kleya` available so coding agents running inside a Node can invoke `kleya space status`, `kleya space artifact publish`, `kleya space verify-commit`, and `kleya space sign-commit` directly.
>
> **Decisions**
>
> - *Rename `kleya remote` to `kleya node` and drop legacy SSH/template verbs.* **Align CLI verbs with the `Nodes` capability name and remove SSH-only surface.** Eliminates duplicate launch/connect paths and keeps CLI help focused on Kleya's post-quantum transport and capabilities.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/cli/specs/02-capability-lifecycle.md` (Add)

> # 02 — Capability, Plugin Management and Multi-Binary Updates
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli
>
> `kleya cap` and `kleya node provider` give users explicit control over which Tier 1 capabilities (`kleya-noded`, `kleya-spaced`) and Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) are installed and enabled on their workstation or on paired Nodes.
>
> ---
>
> ## Trusted plugin discovery (`capabilities.bin_dir`)
>
> `kleya` discovers executables matching `kleya-<cap>d`, `kleya-node-<provider>`, and `kleya-auth-<name>` exclusively inside `capabilities.bin_dir` (defaulting to the directory of `current_exe`, fallback `~/.local/bin`), never searching arbitrary untrusted `PATH` directories. Before spawning any plugin binary, `kleya` verifies:
>
> 1. Both `bin_dir` and the executable are owned by the effective UID (or `root` for read-only system installs), are regular files (no symlink escaping `bin_dir`), and are not group- or world-writable (`mode & 0o022 == 0`).
> 2. Missing plugins never trigger silent downloads when `capabilities.auto_install = false`; `kleya` fails with `ConfigInvalid` (2) printing the exact `kleya cap enable <cap>` or `kleya node provider enable <provider>` command.
>
> ---
>
> ## Local and remote lifecycle operations
>
> 1. **`kleya cap list [--node HANDLE] [--json]`** queries `kleyad.sock` (`ListCapabilities`, or `RemoteCoreRequest::ListCapabilities` on `--node`) and prints `CapabilityStatus` records showing capability name, binary path, installed state, running state, revision, ALPN, and control socket.
> 2. **`kleya cap enable <cap> [--node HANDLE]`**:
>    - Verifies `<cap>` is a known capability (`nodes`, `spaces`, or future registered capability) and resolves the target host's target triple (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`).
>    - If `kleya-<cap>d` is absent (or older than `kleya`'s version), downloads `kleya-<cap>d-<target>.tar.xz` over TLS 1.3 with `X25519MLKEM768` preferred first, verifies length and `BLAKE3` digest against the matching release's `blake3.sum`, and installs it in `bin_dir` (locally) or pushes it via `CoreFrame::InstallCapability` (remotely) followed by `CoreFrame::EnableCapability`.
> 3. **`kleya cap disable <cap> [--node HANDLE]`** stops the capability's service unit or background daemon cleanly (flushing dirty Space leases before stopping `kleya-spaced` unless `--force`), unregisters its ALPN from `kleyad`, and marks it disabled without deleting user data.
> 4. **`kleya node provider [list | enable <provider> | disable <provider> | update [<provider>]]`**:
>    - `list` scans `bin_dir` for valid `kleya-node-<provider>` binaries, calls `DescribeProvider` (`node-provider/v1`), and prints `ProviderPluginStatus` records (including third-party plugins dropped into `bin_dir`).
>    - `enable <provider>` downloads and verifies `kleya-node-<provider>-<target>.tar.xz` against `blake3.sum` for first-party providers (such as `aws`), or validates an already-present custom plugin binary in `bin_dir`.
>    - `disable <provider>` removes it from the enabled provider list without deleting provider cloud state.
> 5. **`kleya update [--check] [--yes] [--version V] [--pre]`**:
>    - Resolves the target release and verifies `blake3.sum` before `--check` exits 0.
>    - Builds an `UpdatePlan` of `BinaryUpdateEntry` records listing `kleya`, `kleyad`, and every locally installed first-party capability or plugin binary (`kleya-spaced`, `kleya-noded`, `kleya-node-aws`, `kleya-enroll-aws`), downloads and verifies all archives in the plan against `blake3.sum`, atomically swaps all binaries, stops `kleyad` if idle (leaving active `kleya-spaced` mounts running on their mapped inodes), and reminds the operator that paired Nodes can update via `kleya node update` or `kleya cap update --node`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - First-party binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) publish together in the same GitHub release with one `blake3.sum` asset.
>
> **Decisions**
>
> - *Trusted `bin_dir` discovery over arbitrary `PATH` lookup.* **Execute Tier 2 plugins only from `capabilities.bin_dir` after UID/permission checks.** Prevents Trojan binaries placed in a project directory or mutable `PATH` entry from intercepting cloud or auth invocations while still letting operators install third-party plugins explicitly.
> - *Explicit enablement by default (`auto_install = false`).* **Require explicit opt-in before downloading additional capability or provider binaries.** Prevents surprising network fetches during ordinary CLI invocations while allowing power users to set `auto_install = true`.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/cli/specs/03-provisioning-and-orchestration.md` (Add)

> # 03 — Pluggable Provider Provisioning and Cross-Capability Orchestration
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli
>
> `kleya` orchestrates compute provisioning through out-of-process `node-provider/v1` plugins, Core host enrollment through `kleyad`, and cross-capability Space attachment through `kleya-spaced` in one transactional UX without coupling Spaces to compute providers.
>
> ---
>
> ## Cross-capability workflows
>
> - **Single-pass Node + Space launch (`kleya launch [--provider <p>] --space <space> --ws <ws> [--connect]`):**
>   1. Resolves `<p>` from `--provider`, `KLEYA_PROVIDER`, or `Config.default_provider`, validates local inputs (`SpaceConfig`, `RemoteMachine`, `RemoteJob`, terminal requirement for `--connect`), unlocks `KeyEnvelope` once in `kleya` memory, and spawns trusted `kleya-node-<p>` (`node-provider/v1`) for the duration of the launch.
>   2. Calls `EnrollmentPreflight` (when `--enrollment secret`) and `Launch` + `WaitRunning` on `kleya-node-<p>`, passing `enabled_capabilities = ["nodes", "spaces"]` and `[providers.<p>]` config; on `--enrollment secret`, `kleya` passes `EnrollmentSeal` responses to `kleyad` to complete `kleya/core/1` post-quantum enrollment.
>   3. Ensures `kleya-noded` and `kleya-spaced` are installed and enabled on the Node via `CoreFrame::InstallCapability` / `EnableCapability`.
>   4. Queries the remote `kleya-spaced`'s `(IrohEndpointId, HybridSigningPublicKey, mlkem768_encaps_key)` over `kleyad`'s paired `kleya/core/1` session (`CoreFrame::CapabilityControl` carrying `SpaceIpcRequest::EnrollInfo`), mints a bounded `SpaceGrant` + `ML-KEM-768`-encapsulated subkey bundle, delivers it via `CoreFrame::CapabilityControl` carrying `SpaceIpcRequest::AttachGrant` to mount `~/space/<space>` and attach `ws/<ws>`, and zeroizes root keys in `kleya` memory.
>   5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.
> - **Attaching a Space to an existing Node (`kleya space attach <space> --node <handle> --ws <ws>`):** Performs steps 3–4 directly over the paired `kleya/core/1` session via `kleyad.sock` — zero compute provider plugin invocation when `<handle>` matches a paired `HostBinding`.
> - **Graceful Space lease release on termination (`kleya terminate <handle>`):** Before invoking `kleya-node-<p>` `Terminate`, checks whether the Node holds active Space leases in local Space configs; if reachable, requests graceful flush and `ws release` over `kleyad`, invokes `Terminate` on `kleya-node-<p>`, removes `HostBinding` upon authoritative termination confirmation, and records provider-confirmed termination so another host can safely take over any remaining lease.
> - **Non-cloud Nodes (`bare-metal`, `macos`, `container`):** `kleya node enroll <name> --endpoint <endpoint-id> --fingerprint <hex>` creates and pairs a `HostBinding` directly via `kleyad` without spawning any `kleya-node-<p>` plugin.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Additional compute providers (`kleya-node-hetzner`, `kleya-node-gcp`, `kleya-node-docker`, third-party plugins) implement `node-core`'s `node-provider/v1` stdio JSON-RPC protocol without modifying `kleya`, `kleyad`, `kleya-noded`, or `kleya-spaced`.
>
> **Decisions**
>
> - *Out-of-process `node-provider/v1` child per invocation.* **Spawn `kleya-node-<p>` once for the lifetime of a cloud provisioning command and exchange typed JSON-RPC messages over stdin/stdout.** Keeps all cloud compute SDKs out of `kleya`, adds negligible (~2–5 ms) overhead against cloud API calls, and maps SIGINT cleanly to a `cancel` RPC before EOF teardown.
> - *Native bus orchestration over cross-CLI shelling.* **Drive remote Node enrollment, capability push, and Space attachment through `kleyad.sock` typed RPCs.** Eliminates brittle stdout parsing, secret-bearing shell pipelines, and duplicate provider lookups.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/cli/specs/canonical-types.schema.json` (Add)

Create `.specs/cli/specs/canonical-types.schema.json` containing the Draft 2020-12 definitions in item 2 of `Type changes` below.

---

## Type changes

1. Update root [`canonical-types.schema.json`](../../canonical-types.schema.json) (breaking Nodes clean-break replacement of `Config` removing legacy `ssh`/`keys`/`templates`/`defaults`/`bootstrap` in favor of `default_provider`, `capabilities`, `credentials`, and opaque `providers`; `ExitCode` gains `75`; `Error.oneOf` removes legacy SSH/template/keypair variants and appends `LeaseFenced` and `PluginFailed`):

```json
{
  "$comment": "Fragment for 2026-12-21-unified_cli_and_capabilities. Folds into .specs/canonical-types.schema.json on merge after 2026-12-21-core_daemon_and_capability_bus.",
  "$defs": {
    "Config": {
      "$comment": "Breaking replacement of Config for Nodes clean break (removes legacy bootstrap, default_profile, default_region, defaults, keys, provider, ssh, templates).",
      "type": "object",
      "description": "Top-level provider-neutral Kleya configuration across TOML, YAML, JSON, and JSONC.",
      "additionalProperties": false,
      "properties": {
        "default_provider": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "#/$defs/PluginName" }
          ]
        },
        "capabilities": { "$ref": "#/$defs/CapabilitiesCfg" },
        "credentials": { "$ref": "#/$defs/SessionSources" },
        "providers": {
          "type": "object",
          "description": "Opaque per-plugin configuration tables validated by each kleya-node-<name> plugin.",
          "propertyNames": { "$ref": "#/$defs/PluginName" },
          "additionalProperties": { "type": "object" },
          "default": {}
        }
      }
    },
    "ExitCode": {
      "type": "integer",
      "description": "Kleya status categories excluding foreground child exit status passthrough.",
      "enum": [0, 1, 2, 3, 4, 6, 8, 9, 10, 70, 74, 75, 130]
    },
    "CapabilitiesCfg": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": {
          "type": "array",
          "items": { "$ref": "#/$defs/CapabilityName" },
          "default": ["nodes"]
        },
        "auto_install": {
          "type": "boolean",
          "default": false
        },
        "bin_dir": {
          "type": ["string", "null"],
          "minLength": 1
        }
      }
    }
  }
}
```

2. Create `.specs/cli/specs/canonical-types.schema.json`:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://kleya.dev/schemas/cli-canonical-types.schema.json",
  "title": "kleya CLI canonical types",
  "description": "Capability and plugin inventory, multi-binary update plan, and versioned JSON output envelopes emitted by the kleya CLI.",
  "$defs": {
    "CapabilityStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["capability", "installed", "enabled", "running"],
      "properties": {
        "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
        "installed": { "type": "boolean" },
        "enabled": { "type": "boolean" },
        "running": { "type": "boolean" },
        "binary_path": { "type": ["string", "null"], "minLength": 1 },
        "revision": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "alpn": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/AlpnName" }
          ]
        },
        "control_socket": { "type": ["string", "null"], "minLength": 1 }
      }
    },
    "ProviderPluginStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "binary_path", "protocol", "enrollment_modes"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "binary_path": { "type": "string", "minLength": 1 },
        "protocol": { "const": "node-provider/v1" },
        "version": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "enrollment_modes": {
          "type": "array",
          "minItems": 1,
          "items": { "enum": ["secret", "fingerprint"] }
        }
      }
    },
    "BinaryUpdateEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["binary", "target", "archive", "blake3", "action"],
      "properties": {
        "binary": {
          "type": "string",
          "pattern": "^kleya(|d|-noded|-spaced|-node-[a-z][a-z0-9-]{0,31}|-enroll-[a-z][a-z0-9-]{0,31}|-auth-[a-z][a-z0-9-]{0,31})$"
        },
        "target": { "enum": ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"] },
        "archive": { "type": "string", "minLength": 1 },
        "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "action": { "enum": ["replace", "stage-only", "unchanged"] }
      }
    },
    "UpdatePlan": {
      "type": "object",
      "additionalProperties": false,
      "required": ["current_version", "target_version", "entries"],
      "properties": {
        "current_version": { "type": "string", "minLength": 1 },
        "target_version": { "type": "string", "minLength": 1 },
        "entries": {
          "type": "array",
          "minItems": 1,
          "items": { "$ref": "#/$defs/BinaryUpdateEntry" }
        }
      }
    },
    "CliEnvelope": {
      "description": "Versioned structured JSON output envelope for capability, plugin, and Space CLI commands.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["version", "items"],
          "properties": {
            "version": { "const": "1" },
            "items": {
              "type": "array",
              "anyOf": [
                { "items": { "$ref": "#/$defs/CapabilityStatus" } },
                { "items": { "$ref": "#/$defs/ProviderPluginStatus" } },
                { "items": { "type": "object" } }
              ]
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["version", "data"],
          "properties": {
            "version": { "const": "1" },
            "data": { "type": "object" }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

1. Split `crates/kleya-aws/src/session.rs` into `crates/kleya-auth-aws` (`aws-config` SSO + `aws-sdk-sts` only), remove `kleya-aws` and `iroh` from `crates/kleya-cli/Cargo.toml`, and delete legacy SSH/template modules (`attachment.rs`, `ssh_probe.rs`, `key_store_fs.rs`, `TemplateCommand`, `launch --ssh`) from `kleya-cli` and `kleya-core`.
2. Add trusted `bin_dir` discovery and stdio JSON-RPC clients in `crates/kleya-cli/src/plugin.rs` for `kleya-node-<provider>` (`node-provider/v1`) and `kleya-auth-<name>` (`describe`/`issue`), plus `crates/kleya-cli/src/bus.rs` for `kleya-ipc`.
3. Replace `RemoteCommand` with `NodeCommand` (adding `NodeCommand::Provider`), add `SpaceCommand` and `CapCommand` in `crates/kleya-cli/src/clap_args.rs:50`, and remove `Cmd::Service`, `Cmd::Template`, and `DaemonCommand::Serve` from `kleya-cli`.
4. Extend `crates/kleya-cli/src/update/` to resolve `UpdatePlan` across `kleya`, `kleyad`, and installed first-party capability and provider binaries against one `blake3.sum` asset, using `stage-only` when `kleya-spaced` has active mounts.
5. Replace `Config` in `crates/kleya-core/src/config.rs` with `default_provider`, `CapabilitiesCfg`, `SessionSources` (`credentials`), and opaque `providers` map (`#[serde(deny_unknown_fields)]`), and update `crates/kleya-core/src/error.rs` and `crates/kleya-cli/src/exit_code.rs` for `LeaseFenced` (`75`), `PluginFailed` (`70`), and removal of SSH-only variants.

---

## Merge plan

1. Merge after [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) has landed and once `kleya-cli` and `kleya-auth-aws` pass R3 + R1 checks.
2. Apply the `02-cli-surface.md`, `03-configuration.md`, `07-error-model.md`, and `11-credentials-and-sso.md` blocks and bump each page's `**Date:**`.
3. Fold `Config`, `CapabilitiesCfg`, `ExitCode` (with `75`), and updated `Error` variants (`LeaseFenced`, `PluginFailed`) into `.specs/canonical-types.schema.json`.
4. Create `.specs/cli/README.md`, `.specs/cli/specs/00-overview.md` through `03-provisioning-and-orchestration.md`, and `.specs/cli/specs/canonical-types.schema.json` from the blocks above.
5. Flip `**Status:**` to `Merged · **Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/`, update relative canonical links from `../` to `../../`, and move its `.specs/README.md` entry under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- `kleya` runs interactively on Linux (x86_64/aarch64) and macOS (aarch64) workstations and is installed on Linux Nodes for agent-invoked `kleya space` commands.

**Decisions**

- *Drop legacy SSH and EC2 launch-template support completely.* **Remove `launch --ssh`, `kleya template`, `FsKeyStore`, SSH forwarding, and SSH `SendEnv` helpers in the Nodes clean break.** Eliminates dual code paths, SSH-only error variants, and AWS template baggage from `kleya-core` and `kleya-cli`.
- *Split `kleya-auth-aws` out of `kleya-aws` and generalize `kleya-auth-<name>` plugins.* **Keep only the 120-line AWS SSO + STS session verifier inside `kleya` and move all compute SDKs into out-of-process `kleya-node-<provider>` plugins.** Keeps `kleya` fast and small while preserving built-in multi-cloud session auth.
- *Remove `iroh` from `kleya-cli` completely.* **Route all mesh communication through `kleyad.sock` rather than keeping an embedded direct-mode `iroh` fallback inside `kleya`.** Guarantees one durable `EndpointId` per host across all capabilities and simplifies socket fallback via `/tmp/kleya-<uid>/`.
- *Add `75` (`LeaseFenced`) to global `ExitCode`.* **Reserve exit code `75` across the unified `kleya` CLI.** Lets scripts and coding agents distinguish Space split-brain fencing from generic I/O (`74`) cleanly.

**Open questions**

- (None at this stage.)

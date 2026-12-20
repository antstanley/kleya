# 02 — CLI Surface

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The CLI is a `clap` derive tree rooted at [`clap_args::Cli`](../crates/kleya-cli/src/clap_args.rs). `main.rs` (~50 lines) parses argv, closes inherited descriptors above stderr before building the current-thread Tokio runtime when entering `daemon serve`, installs the SIGINT handler, and hands a parsed `Cli` to `dispatch::run`. Cloud operations use core services. Dispatch also handles local output and completions.

---

## Responsibilities

Operator commands load and validate local configuration. Construct SSH dependencies only for operations that use them. Linux service commands (`kleya service`) and local daemon commands (`kleya daemon`) bypass operator configuration and provisioning setup. `kleya update` runs before configuration and credentials are loaded and uses neither. Foreground service commands return child status separately from core errors.

1. Parse flags and environment bindings into Cli, then load ParsedConfig separately when required by the subcommand.
2. Build adapter instances (`AwsEc2`, `FsKeyStore` for SSH) and inject them into the matching service in `kleya_core::commands` or remote service orchestration.
3. Marshal service results into stdout, JSON when `--json` is present.
4. Map `kleya_core::Error` to the documented exit codes; print the error display via `tracing::error!` before exiting.
5. Propagate Ctrl-C through a `tokio_util::sync::CancellationToken` shared with every poll loop and service wait.

---

## Global flags

| Flag | Env | Default | Effect |
|---|---|---|---|
| `--config <path>` | `KLEYA_CONFIG` | search order in [03-configuration.md](03-configuration.md) | Force a specific config file |
| `--profile <p>` | `KLEYA_PROFILE` | unset | `--profile <name>` overrides `KLEYA_PROFILE`. A blank selected name returns ConfigInvalid before any AWS call. The profile selects SDK configuration and does not verify account identity. |
| `--provider <p>` | `KLEYA_PROVIDER` | config or `aws` | Select adapter. Only `aws` parses. |
| `--region <r>` | `KLEYA_REGION` | `eu-west-1` (built-in default) | Override the AWS region |
| `-v` / `--verbose` | — | off | Repeatable: 1 → `debug`, 2+ → `trace` for `tracing-subscriber` |
| `--log-format text\|json` | `KLEYA_LOG_FORMAT` | `text` | Switch the `tracing-subscriber` layer |
| `--expected-account <id>` *(hidden)* | `KLEYA_EXPECTED_ACCOUNT` | unset | Internal local-terminal handoff guard pinning the verified 12-digit AWS account across child `remote harness --pty` spawns |

Clap handles `-h` / `--help` and top-level `-V` / `--version` before setup. Flags take precedence over environment bindings. See [AWS selection](11-credentials-and-sso.md).

### Service and update environment variables

| Variable | Scope | Effect |
|---|---|---|
| `KLEYA_SERVICE_AARCH64_URL`, `KLEYA_SERVICE_AARCH64_SHA256` | `kleya launch` (service, `amazon-linux-2023-arm64`) | Required URL (`https://` or `s3://`, with `s3://` requiring `--enrollment secret`) and 64-hex SHA-256 digest of the initial Linux aarch64 service binary verified on first boot |
| `KLEYA_SERVICE_X86_64_URL`, `KLEYA_SERVICE_X86_64_SHA256` | `kleya launch` (service, `amazon-linux-2023-x86_64`) | Required URL (`https://` or `s3://`, with `s3://` requiring `--enrollment secret`) and 64-hex SHA-256 digest of the initial Linux x86_64 service binary verified on first boot |
| `KLEYA_AWS_ENROLLMENT_KEY_ARN`, `KLEYA_AWS_ENROLLMENT_PROFILE_ARN` | `kleya launch` (`--enrollment secret`) | Symmetric KMS key ARN and single-role EC2 instance-profile ARN in the active AWS account used to seal and deliver automatic enrollment proofs |
| `KLEYA_NO_DAEMON` | `kleya connect`, `kleya remote`, `kleya launch` | When set to `1`, bind the durable controller endpoint directly in the foreground invocation instead of starting or reusing the local daemon (requires the daemon to be stopped) |
| `KLEYA_NO_COMPRESSION` | `kleya remote exec`, `harness`, `copy` | When set to `1`, disable zstd level 1 stream compression on pipe-mode process streams and file copy transfers |
| `KLEYA_ALLOW_REVISION_MISMATCH` | `kleya connect`, `kleya remote` | When set to `1`, permit operations against a paired service announcing a different build revision |
| `KLEYA_UPDATE_API_URL` | `kleya update`, `kleya remote update` | Override the HTTPS GitHub Releases API base URL for release and tag-commit verification |

---

## Subcommands

Top-level help pairs each verb with a purpose. Template and config help describe every nested action. Command help explains positional targets, accepted choices and the effect of each flag.
Launch help distinguishes service readiness from legacy `--ssh` Running, TCP readiness and cloud-init completion. For `--ssh`, explicit wait wins and regeneration replaces an orphaned cloud key; dry-run may consult SSM in either mode.
Termination help distinguishes a managed name lookup from direct ID termination without an ownership check. Help for destructive commands and `update` explains the default refusal and `--yes`. List help identifies the versioned JSON envelope. Connect help explains that `--print` applies to legacy SSH boxes and still resolves the instance and key.

```text
kleya service [fingerprint | revision]
kleya daemon status
kleya daemon stop
kleya launch [--service | --ssh] [--name NAME] [--instance-type TYPE] [--market spot|on-demand]
             [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap] [--enrollment secret|fingerprint]
             [--machine FILE] [--remote-job FILE] [--connect]
kleya connect HANDLE [--instance-id ID]
kleya remote configure HANDLE FILE
kleya remote apply HANDLE FILE
kleya remote exec HANDLE -- PROGRAM [ARG...]
kleya remote harness HANDLE [--pty] -- PROGRAM [ARG...]
kleya remote terminal HANDLE [--local-adapter FILE] -- PROGRAM [ARG...]
kleya remote copy HANDLE SOURCE DEST [--force] [--resume]
kleya remote enroll HANDLE --fingerprint HEX
kleya remote update HANDLE [--binary FILE]
kleya remote revoke HANDLE
kleya update [--check] [--yes|-y] [--version <V>] [--pre]
```

### `kleya service` and `kleya daemon`

On Linux `kleya service` runs the installed unit's service. `kleya service fingerprint` prints the 64-character lowercase hex `BLAKE3` fingerprint derived over the box's existing durable 32-byte `Ed25519` transport public key and durable 1,952-byte `ML-DSA-65` post-quantum public key without starting an endpoint or generating keys. `kleya service revision` prints the revision the executable is built from; a box runs this on a pushed executable before accepting it.

`kleya daemon status` and `kleya daemon stop` inspect and stop the local connection daemon. They load no operator configuration and need no provider credentials. Status prints `stopped`, `running connections=N` or `running busy`. Stop prints `stopped` or fails while an invocation is active. Both print `disabled` with the reason when the socket path exceeds the platform limit.

### `kleya launch`

Service mode is the default. Only `launch --ssh` opts into SSH. Explicit `--template`, configured `bootstrap.user_data_path`, `--regenerate-key` and explicit SSH-only flags conflict with service mode. Reject them before provisioning and explain how to explicitly select legacy mode. Ignore configured template entries, SSH attachment preferences and `bootstrap.enable_credential_forwarding` in service mode after normal config validation. Never infer SSH launch mode from a template, config file or environment variable. Never switch transports on connection failure. Machine and job options conflict with `--ssh`.

Service launches default to `--enrollment secret`. Select `--enrollment fingerprint` before launch to avoid a secret delivery dependency. Explicit enrollment options conflict with `--ssh`. After a real fingerprint launch print the controller ID, target and verification instructions on stderr. Dry-run skips prompting and readiness. When a real fingerprint launch requests readiness, read the independently obtained full fingerprint from the controlling terminal before work. Without a terminal, reject that combination before launch. For a pending fingerprint launch without requested readiness, print an `enroll with: kleya remote enroll <id> --fingerprint BLAKE3_HEX` hint on stdout before the `connect with:` hint. Until explicit verification succeeds, other operations on that pending fingerprint binding stop with enrollment instructions.

```sh
kleya launch --name dev-box --machine machine.json --remote-job dev.json --connect
```

#### Legacy SSH mode (`kleya launch --ssh`)

`launch --ssh --connect` uses the same source resolution and confirmations as legacy SSH connect. Before provisioning, validate the merged selection, the syntax of any active external override and the presence of a binding or documented default for each active preset without an override. Installed tools and live identities are checked only during attachment. A later authorization failure leaves the launched instance running and the printed instance handle available for recovery. A dry run or a launch without attachment never consults a session provider.

`launch --ssh` accepts the same credential flags only with `--connect`. Explicit credential flags with dry-run or without attachment fail before provisioning. Configured presets have no effect on non-attaching launches. Launch has no print flag.

`launch --ssh` accepts forwarding flags only with `--connect` and without dry-run. Reject other explicit combinations before provisioning. Configured forwards apply only to SSH attachment. Print remains specific to connect.

Launches a spot (default) instance from a template when `--ssh` is selected:

```
kleya launch --ssh [--template <name>] [--name <instance-name>]
             [--instance-type <t>] [--market spot|on-demand]
             [--connect] [--wait-bootstrap] [--no-wait-bootstrap]
             [--dry-run] [--regenerate-key]
             [-L LISTEN:DEST] [-R LISTEN:DEST] [--forward-path LOCAL:REMOTE]
             [--creds PRESETS] [--no-creds PRESETS]
```

| Flag | Effect |
|---|---|
| `--service` / `--ssh` | Select persistent iroh service mode (default) or legacy SSH template provisioning |
| `--enrollment secret\|fingerprint` | Service enrollment method (`secret` by default; conflicts with `--ssh`) |
| `--machine <file>` | Replace persistent `RemoteMachine` settings on a service launch (conflicts with `--ssh`) |
| `--remote-job <file>` | Run a local `RemoteJob` document on a service launch (conflicts with `--ssh`) |
| `--template <name>` | With `--ssh`, select a provider template by name. Missing templates are created automatically. |
| `--name <instance-name>` | Tag the instance with this `Name`; auto-generated `kleya-<adj>-<animal>` if omitted |
| `--instance-type <t>` | Override the instance type for this run |
| `--market spot\|on-demand` | Request spot options or select on-demand (omitting template market override on `--ssh`). |
| `--connect` | Open an iroh login shell in service mode, or after SSH is reachable on `--ssh`, `execvp` ssh |
| `--wait-bootstrap` | Wait for authenticated bootstrap readiness (service) or run `cloud-init status --wait` over SSH (`--ssh`) |
| `--no-wait-bootstrap` | Skip readiness on service launches without work; on `--ssh --connect`, opt out of the cloud-init wait (TCP-22 readiness only) |
| `--dry-run` | Resolve the AMI and print one plan line on stdout without provisioning, independent of the log filter. |
| `--regenerate-key` | With `--ssh`, replace an orphaned remote key when its local private key is absent |

**Effective SSH wait rule** (single function `dispatch::effective_wait_bootstrap`, unit-tested, `launch --ssh` only):

```
wait = args.wait_bootstrap || (args.connect && !args.no_wait_bootstrap)
```

With `--dry-run`, dispatch returns before any wait. For a real `--ssh` launch, `--wait-bootstrap` alone waits without auto-attach; `--connect` alone implies wait; `--connect --no-wait-bootstrap` keeps `--connect` but skips the cloud-init poll. In service mode, `--machine`, `--remote-job`, `--wait-bootstrap` and `--connect` all require authenticated readiness and reject `--no-wait-bootstrap`. See [06-launch-and-connect.md](06-launch-and-connect.md) for the orchestration timeline.

### `kleya list`

```
kleya list [--json]
```

Lists instances tagged `kleya:managed=true` in the active region. Tab-separated columns by default: `id`, `name`, `state`, `public_dns`. `--json` emits a versioned object as described below.

### `kleya connect`

Resolve service handles to managed instances with the existing ambiguity and explicit ID rules. Launch uses the returned ID. Connect routes service boxes to a login shell over an iroh PTY. Service connect and PTY harness require a local terminal; reject service launch with `--connect` and no terminal before real provisioning (dry-run skips terminal checks). Reject explicit credential, forwarding, tmux and `--print` options for service targets before invoking any SSH helper. Positively identified SSH boxes retain their connect behavior below. Require positive legacy identification before SSH attachment. An unknown transport fails closed. A missing binding, unreachable service or failed authentication never triggers SSH fallback.

For identified legacy SSH boxes, help points to `[ssh.credential_sources]` for source selection and explains the optional external override. For example, `kleya connect box --creds aws,github --print` previews the two names and delivery mode without revealing source selectors, identities or store entries. Interactive confirmation identifies the destination, preset, provider and intended public identity on stderr.

Repeatable `--creds` and `--no-creds` accept comma-separated preset names. A name in both lists, an empty element or an unknown name fails with ConfigInvalid before remote work. Repetition within one list is idempotent. Explicit choices override configuration.
With `--print`, stdout remains one shell-quoted SSH command. A separate stderr summary names the selected presets and delivery policy only. Preview performs ordinary instance and key resolution without credential lookup, forwarding, staging, cleanup or session execution.

An explicit opt-out that clears the selection reports `credentials=none` and the delivery mode. Git previews omit the execution-only SSH agent forwarding flag.

Repeatable `-L` and `-R` join a local or remote listener to a destination on the other host. Use `[bind:]port:host:port` or replace either endpoint with an absolute Unix socket path. See the [endpoint grammar](06-launch-and-connect.md#connectserviceplan-orchestration). Repeatable `--forward-path <local:remote>` requests a one-shot directory sync. The two paths must be nonempty and contain no additional colon. Use configuration for paths containing colons.
With `--print`, stdout remains one quoted SSH command including normalized forwards. A separate stderr preview lists sync sources and destinations in execution order. No probe, binding, transfer or attachment occurs.

```
kleya connect <name> [--print] [--no-tmux] [--tmux-session <s>] [--instance-id i-...]
              [-L LISTEN:DEST] [-R LISTEN:DEST] [--forward-path LOCAL:REMOTE]
              [--creds PRESETS] [--no-creds PRESETS]
```

The positional target is required even with `--instance-id`, which takes precedence. Otherwise an `i-` prefix selects ID parsing without name fallback. Name lookup searches managed instances. On legacy SSH targets, direct ID lookup can attach to an instance with a valid `kleya:key` tag even without the managed tag (or a managed instance with a valid `kleya:template` tag via default key fallback), unless a session preset requires management; both SSH paths require a local key and public DNS. Service targets require `kleya:managed=true` and `kleya:transport=iroh` and need neither a local SSH key nor public DNS. See [attachment](06-launch-and-connect.md#key-name-fallback-semantics).

| Flag | Effect |
|---|---|
| `--print` | Legacy SSH only: print the shell-quoted `ssh` argv, retaining empty arguments, and exit 0; do not invoke ssh |
| `--no-tmux` | Legacy SSH only: drop the trailing `tmux new-session -A -s <s>` argv |
| `--tmux-session <s>` | Legacy SSH only: override the configured tmux session name; validated against `^[a-z0-9_-]{1,63}$` |
| `--instance-id i-…` | Resolve directly by AWS instance id; transport and key resolution still apply |

### `kleya remote`

An explicit `remote` command requires a managed service box (`kleya:managed=true` and `kleya:transport=iroh`), including for explicit `i-` IDs.

- `configure HANDLE FILE` replaces persistent `RemoteMachine` settings.
- `apply HANDLE FILE` runs a `RemoteJob` snapshot and its optional local Bash script.
- `exec HANDLE -- PROGRAM [ARG...]` and `harness HANDLE [--pty] -- PROGRAM [ARG...]` start one foreground program with pipes; `harness --pty` uses an interactive PTY. Everything following `--` is literal argv.
- `terminal HANDLE [--local-adapter FILE] -- PROGRAM [ARG...]` asks the configured remote adapter or `--local-adapter` JSON file to create an external terminal session.
- `copy HANDLE SOURCE DEST [--force] [--resume]` moves one regular file from or to the box, verified by BLAKE3. Exactly one of `SOURCE` and `DEST` begins with a colon and names the path on the box. Reject both or neither, and `--resume` on a copy to the box, before connecting. `--force` permits replacing an existing destination file.
- `enroll HANDLE --fingerprint HEX` verifies all 64 hex digits of the independently obtained `BLAKE3` service fingerprint against the authenticated peer's composite `Ed25519` and `ML-DSA-65` identity during the post-quantum enrollment handshake on a pending instance, including recovery from an unavailable delivery adapter. Never replace a paired or revoked binding this way.
- `update HANDLE [--binary FILE]` pushes the service of this build's revision to a paired box. HTTPS release and commit requests enforce TLS 1.3 minimum and require the `aws-lc-rs` `rustls` provider with `X25519MLKEM768` preferred first. See [Updating the service](12-remote-service.md#updating-the-service).
- `revoke HANDLE` disables the controller on a paired box.

```sh
kleya remote configure dev-box machine.json
kleya remote apply dev-box dev.json
kleya remote exec dev-box -- git --version
kleya remote harness dev-box --pty -- claude
kleya remote harness dev-box -- codex exec -
kleya remote terminal dev-box -- agy
kleya remote terminal dev-box --local-adapter desktop.json -- claude
kleya remote copy dev-box :build/out.tar.zst ./out.tar.zst
kleya remote copy dev-box ./patch.diff :
```

### `kleya update` (alias `upgrade`)

`kleya update [--check] [--yes|-y] [--version <V>] [--pre]`. `--check` conflicts with `--yes`, and `--pre` conflicts with `--version`. Runs before configuration and credentials are loaded and uses neither.

1. Refuse a host outside the three released target triples (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`). Read the releases of `antstanley/kleya` from the GitHub API, or the one release `--version` names. `KLEYA_UPDATE_API_URL` names another HTTPS endpoint with the same API.
2. Pick the highest semantic version among releases that are not drafts. A prerelease, by its version or by GitHub's mark, is a candidate only if the running version is a prerelease or `--pre` is given. Without `--version` only a version higher than the running one is installed. With it, any other version is. Verify that the selected release lists `blake3.sum` and `kleya-cli-<target>.tar.xz`; refuse a release missing either asset.
3. Print `current:` and `available:` lines. With `--check`, stop with status 0.
4. Check the executable: resolve `current_exe` through symbolic links, refuse one under a package manager's tree (Homebrew, Nix, snap, `/usr/bin`, `/bin`, `/usr/sbin`), and stage a file beside it to prove the directory is writable.
5. Confirm. `--yes` agrees. Otherwise, if stdin is not a terminal fail with status 2 and change nothing. Otherwise ask, default no. A refusal or SIGINT cancellation during `kleya update` exits with status 10 (`UserAborted`).
6. Download `kleya-cli-<target>.tar.xz` and verify its length and BLAKE3 digest against `blake3.sum` of the same release. A release without `blake3.sum`, or without a line for the archive, is refused. There is no fallback to SHA-256 and no unverified install. HTTPS release requests enforce TLS 1.3 minimum and require the `aws-lc-rs` `rustls` provider with `X25519MLKEM768` preferred first, allowing at most five HTTPS redirects and none to another scheme.
7. Unpack only `kleya-cli-<target>/kleya` with the system `tar`. Copy it beside the running executable and give it that file's mode. Run the copy with `--version` and require `kleya <version>`. It is run there and not where it was unpacked, because a temporary directory may be mounted `noexec`.
8. Flush the copy, rename it over the executable and flush the directory.
9. Stop the local daemon if it is idle, and tell the operator that boxes need `kleya remote update`.

### `kleya terminate`

```
kleya terminate <name> [--yes]
```

A name selects a unique managed instance. Any handle beginning with `i-` takes the ID path and goes directly to termination after syntax validation, without a managed-tag check. Unless `--yes` is present, refusal produces `UserAborted` (10).

### `kleya template`

```
kleya template create --name <n> [--ami ami-...] [--instance-type <t>] [--key-name <k>] [--user-data <path>]
kleya template update --name <n> [--ami ami-...] [--instance-type <t>] [--key-name <k>] [--user-data <path>]
kleya template list   [--json]
kleya template delete <name> [--yes]
```

Create and update build a TemplateSpec from the same inputs. Update looks up the template ID, creates a version and promotes it to default. If promotion fails, the latest version can differ from the default used by launch. Both actions take `--name`. Delete takes a positional name and uses the same confirmation as terminate.

### `kleya completions <shell>`

Dispatch writes a generated script for bash, zsh, fish, elvish or powershell. Like config commands, it goes through configuration and adapter setup.

### `kleya config`

```
kleya config show       # loaded Config before runtime overrides serialised to TOML
kleya config path       # path of the loaded config file, or "<defaults; no file loaded>"
```

`show` round-trips the loaded `Config` through `toml::to_string_pretty`, so the output matches the canonical TOML schema in [03-configuration.md](03-configuration.md) regardless of which source format was used.

---

## Exit codes

Single function `exit_code::code_for(&Error) -> i32` in [exit_code.rs](../crates/kleya-cli/src/exit_code.rs).

See the [complete status table](07-error-model.md#exit-code-mapping).

Any clap parse error exits 2 via clap's own error path before `code_for` is reached.

---

## Output conventions

- Template mutations and termination emit no success record.
- Template rows contain ID, name and latest version with a v prefix.
- Both list commands emit [JsonList](../crates/kleya-core/src/json_envelope.rs) under `--json`. The object contains `version` (string `"1"`) and `items`, an array of Instance or TemplateSummary records. Zero matches give an empty array.
- Kleya writes result payloads to stdout. Diagnostics and confirmation prompts go to stderr. Log format affects diagnostics only.
- A successful `launch --dry-run` writes a single plan line to stdout regardless of verbosity. A failure before result generation leaves stdout empty. Output from an attached SSH process belongs to SSH. See [terminal policy](design-guidelines.md).
- `--log-format json` changes the formatter only. The May 19 review dropped mandatory
  `command`, `region`, `template` and `instance_id` fields. There is no guaranteed `limit_hit` event.
  Kleya does not read the draft `KLEYA_DEBUG_SECRETS` switch.
  See [logging filters](architecture-principles.md#logging-shape).

- Confirmation prompts (`terminate`, `template delete` without `--yes`) write to **stderr** and read one line from stdin. Only trimmed y or yes, ignoring ASCII case, confirms. Blank input or EOF declines.
- Errors are rendered via `tracing::error!(error = %e)` and the process exits with `code_for(&e)`.
- Dry-run prints only its plan line on stdout. Real launch prints the existing instance record with a dash for absent DNS, and when no attachment follows prints the `connect with:` hint on stdout (preceded by the `enroll with:` hint on stdout for a pending fingerprint launch, while controller and fingerprint verification guidance prints on stderr). Launch and apply report job progress on stderr, labelled by step and channel. Standalone apply returns status only. Configure, enroll and revoke have no success payload. Prompts go to stderr and never consume piped program input. Foreground exec and harness reserve stdout for child stdout or PTY bytes. Pipe mode forwards child stderr to stderr. Kleya diagnostics also use stderr and never enter the child's input. Terminal prints the adapter's session reference and a newline on success. Copy prints `copied N bytes blake3=HEX` once the destination has its final name and nothing before. No payloads enter tracing.

---

## SIGINT handling

`main.rs` spawns a `tokio::signal::ctrl_c()` listener and routes a single cancel into `dispatch::run`. The token is cloned into:

- `LaunchService::run` via `LaunchOpts.cancel` → `Deadline.cancel` for `instance_wait_running`.
- `ssh_probe::probe_ssh_ready` during TCP readiness.
- `wait_cloud_init_cancellable` during the bootstrap SSH command. Cancellation drops the child with kill-on-drop enabled.

Both poll loops use `kleya_core::util::wait_or_cancel` to observe cancellation without waiting for the next interval to elapse, returning `Error::Cancelled { instance }` (exit code 130).

Cancellation also covers service enrollment, readiness, file transfer and attached remote processes. In raw PTY mode Ctrl-C is a keystroke sent to the child; external SIGINT still cancels the invocation.

---

## Assumptions and open questions

**Assumptions**

- Only SSH operations need a local `ssh` executable on the operator's `PATH`. A missing executable can fail during SSH setup before process replacement. Both setup I/O and failed exec return status 74.
- TTY is available for the interactive confirm prompts. There is no `--no-confirm` global flag; per-command `--yes` is the documented escape hatch.
- The operator's argv parser is GNU-compatible — `--flag=value` and `--flag value` are equivalent everywhere clap accepts them.

**Decisions**

- *Stable exit-code mapping.* **Stable categories can group multiple variants.** Operators and agents script against these; reassigning a code is a breaking change.
- *`--name` flag on `template update`.* **Both `create` and `update` use `--name` rather than a positional argument.** Older drafts of the design doc had `update <name>` as positional; the consistency win for autocomplete and shell scripts beat the few keystrokes saved.
- *Bootstrap wait.* **Kept explicit wait precedence (`--no-wait-bootstrap` opt-out on `--connect`) for SSH only.** Service work requires authenticated readiness.
- *`Cmd::Config Show` round-trips through `toml::to_string_pretty`.* **`kleya config show` always prints TOML regardless of source format.** YAML/JSON/JSONC inputs are normalised to the canonical TOML for human review; serde guarantees the round-trip since all `Config*` structs derive `Serialize + Deserialize`.

**Open questions**

- Should direct termination by ID enforce the same ownership filter as name lookup?

# 02 — CLI Surface

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The CLI is a `clap` derive tree rooted at [`clap_args::Cli`](../crates/kleya-cli/src/clap_args.rs). `main.rs` (~30 lines) parses argv, installs the SIGINT handler, and hands a parsed `Cli` to `dispatch::run`. Cloud operations use core services. Dispatch also handles local output and completions.

---

## Responsibilities

1. Parse flags and environment bindings into Cli, then load ParsedConfig separately.
2. Build adapter instances (`AwsEc2`, `FsKeyStore`) and inject them into the matching service in `kleya_core::commands`.
3. Marshal service results into stdout, JSON when `--json` is present.
4. Map `kleya_core::Error` to the documented exit codes; print the error display via `tracing::error!` before exiting.
5. Propagate Ctrl-C through a `tokio_util::sync::CancellationToken` shared with every poll loop.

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

Clap handles `-h` / `--help` and top-level `-V` / `--version` before setup. Flags take precedence over environment bindings. See [AWS selection](11-credentials-and-sso.md).

---

## Subcommands

Top-level help pairs each verb with a purpose. Template and config help describe every nested action. Command help explains positional targets, accepted choices and the effect of each flag.
Launch help distinguishes Running, TCP readiness and cloud-init completion. It explains that explicit wait wins, dry-run may consult SSM and regeneration replaces an orphaned cloud key.
Termination help distinguishes a managed name lookup from direct ID termination without an ownership check. Help for both destructive commands explains the default refusal and `--yes`. List help identifies the versioned JSON envelope. Connect help explains that printing still resolves the instance and key.

### `kleya launch`

`launch --connect` uses the same source resolution and confirmations as connect. Before provisioning, validate the merged selection, the syntax of any active external override and the presence of a binding or documented default for each active preset without an override. Installed tools and live identities are checked only during attachment. A later authorization failure leaves the launched instance running and the printed instance handle available for recovery. A dry run or a launch without attachment never consults a session provider.

Launch accepts the same credential flags only with `--connect`. Explicit credential flags with dry-run or without attachment fail before provisioning. Configured presets have no effect on non-attaching launches. Launch has no print flag.

Launch accepts forwarding flags only with `--connect` and without dry-run. Reject other explicit combinations before provisioning. Configured forwards apply only to attachment. Print remains specific to connect.

Launches a spot (default) instance from a template.

```
kleya launch [--template <name>] [--name <instance-name>]
             [--instance-type <t>] [--market spot|on-demand]
             [--connect] [--wait-bootstrap] [--no-wait-bootstrap]
             [--dry-run] [--regenerate-key]
             [-L LISTEN:DEST] [-R LISTEN:DEST] [--forward-path LOCAL:REMOTE]
              [--creds PRESETS] [--no-creds PRESETS]
```

| Flag | Effect |
|---|---|
| `--template <name>` | Select a provider template by name. Missing templates are created automatically. |
| `--name <instance-name>` | Tag the instance with this `Name`; auto-generated `kleya-<adj>-<animal>` if omitted |
| `--instance-type <t>` | Override the template's `instance_type` for this run |
| `--market spot\|on-demand` | Request spot options or omit the override for on-demand. |
| `--connect` | After SSH is reachable, `execvp` ssh. Implies `--wait-bootstrap` unless `--no-wait-bootstrap` is also passed |
| `--wait-bootstrap` | Run `cloud-init status --wait` over SSH before returning |
| `--no-wait-bootstrap` | Opt out of the cloud-init wait when `--connect` is set (TCP-22 readiness only) |
| `--dry-run` | Resolve the AMI and print one plan line on stdout without provisioning, independent of the log filter. |
| `--regenerate-key` | Replace an orphaned remote key when its local private key is absent |

**Effective wait rule** (single function `dispatch::effective_wait_bootstrap`, unit-tested):

```
wait = args.wait_bootstrap || (args.connect && !args.no_wait_bootstrap)
```

With `--dry-run`, dispatch returns before any wait. For a real launch, `--wait-bootstrap` alone keeps current behaviour without auto-attach; `--connect` alone implies wait; `--connect --no-wait-bootstrap` keeps `--connect` but skips the cloud-init poll. See [06-launch-and-connect.md](06-launch-and-connect.md) for the orchestration timeline.

### `kleya list`

```
kleya list [--json]
```

Lists instances tagged `kleya:managed=true` in the active region. Tab-separated columns by default: `id`, `name`, `state`, `public_dns`. `--json` emits a versioned object as described below.

### `kleya connect`

Help points to `[ssh.credential_sources]` for source selection and explains the optional external override. For example, `kleya connect box --creds aws,github --print` previews the two names and delivery mode without revealing source selectors, identities or store entries. Interactive confirmation identifies the destination, preset, provider and intended public identity on stderr.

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

The positional target is required even with `--instance-id`, which takes precedence. Otherwise an `i-` prefix selects ID parsing without name fallback. Name lookup searches managed instances. Direct ID lookup can attach to an instance with a valid `kleya:key` tag even without the managed tag, unless a session preset requires management. Both paths require a local key and public DNS. See [attachment](06-launch-and-connect.md#key-name-fallback-semantics).

| Flag | Effect |
|---|---|
| `--print` | Print the shell-quoted `ssh` argv, retaining empty arguments, and exit 0; do not invoke ssh |
| `--no-tmux` | Drop the trailing `tmux new-session -A -s <s>` argv |
| `--tmux-session <s>` | Override the configured tmux session name; validated against `^[a-z0-9_-]{1,63}$` |
| `--instance-id i-…` | Resolve directly by AWS instance id; key resolution still applies |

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

---

## SIGINT handling

`main.rs` spawns a `tokio::signal::ctrl_c()` listener and routes a single cancel into `dispatch::run`. The token is cloned into:

- `LaunchService::run` via `LaunchOpts.cancel` → `Deadline.cancel` for `instance_wait_running`.
- `ssh_probe::probe_ssh_ready` during TCP readiness.
- `wait_cloud_init_cancellable` during the bootstrap SSH command. Cancellation drops the child with kill-on-drop enabled.

Both poll loops use `kleya_core::util::wait_or_cancel` to observe cancellation without waiting for the next interval to elapse, returning `Error::Cancelled { instance }` (exit code 130).

---

## Assumptions and open questions

**Assumptions**

- `ssh` is on the operator's `PATH`. A missing executable can fail during setup before process replacement. Both setup I/O and failed exec return status 74.
- TTY is available for the interactive confirm prompts. There is no `--no-confirm` global flag; per-command `--yes` is the documented escape hatch.
- The operator's argv parser is GNU-compatible — `--flag=value` and `--flag value` are equivalent everywhere clap accepts them.

**Decisions**

- *Stable exit-code mapping.* **Stable categories can group multiple variants.** Operators and agents script against these; reassigning a code is a breaking change.
- *`--name` flag on `template update`.* **Both `create` and `update` use `--name` rather than a positional argument.** Older drafts of the design doc had `update <name>` as positional; the consistency win for autocomplete and shell scripts beat the few keystrokes saved.
- *`--no-wait-bootstrap` only meaningful with `--connect`.* **Kept the implicit wait for attachment.** Operators can skip the wait on connect. An explicit wait wins even with both flags.
- *`Cmd::Config Show` round-trips through `toml::to_string_pretty`.* **`kleya config show` always prints TOML regardless of source format.** YAML/JSON/JSONC inputs are normalised to the canonical TOML for human review; serde guarantees the round-trip since all `Config*` structs derive `Serialize + Deserialize`.

**Open questions**

- Should direct termination by ID enforce the same ownership filter as name lookup?

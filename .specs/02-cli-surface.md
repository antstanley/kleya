# 02 — CLI Surface

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The CLI is a `clap` derive tree rooted at [`clap_args::Cli`](../crates/kleya-cli/src/clap_args.rs). `main.rs` parses argv, constructs the Tokio runtime, installs the SIGINT handler, and hands a parsed `Cli` to `dispatch::run`. See [`cli/specs/01-command-tree.md`](cli/specs/01-command-tree.md) for the complete per-package command matrix.

---

## Responsibilities

`kleya` is the unified human and agent CLI across Core (`kleyad`), Nodes (`kleya-noded` and `kleya-node-<provider>` compute plugins), Spaces (`kleya-spaced`), and future pluggable capabilities. Cloud compute provisioning commands dispatch to the selected `kleya-node-<provider>` plugin over stdio JSON-RPC (`node-provider/v1`); `kleya daemon`, `kleya cap` (local), `kleya space` (without `--node`), enrolled bare-metal/macOS `kleya node` commands, and `kleya update` require no cloud compute provider plugin or cloud credentials. `kleya` links only lightweight operator session auth (`kleya-auth-aws` for AWS SSO + STS, plus tool/keychain adapters and `kleya-auth-<name>` plugins) and zero `iroh`, EC2/SSM/IAM/KMS, NFS, `redb`, or S3 crates. Foreground Node and Space `exec`/`harness` commands pass through child exit status separately from core errors. See [`cli/specs/01-command-tree.md`](cli/specs/01-command-tree.md).

1. Parse flags and environment bindings into `Cli`, then load `ParsedConfig` separately when required by the subcommand.
2. Connect to local `kleyad.sock` / `kleyad-streams.sock` / `caps/<cap>/<instance>.sock` or spawn trusted Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) from `capabilities.bin_dir`.
3. Marshal command results into stdout, emitting versioned JSON envelopes when `--json` is present.
4. Map `kleya_core::Error` to the documented exit codes; print diagnostics via `tracing::error!` on stderr before exiting.
5. Propagate Ctrl-C through a `tokio_util::sync::CancellationToken` shared with every poll loop, plugin RPC, and capability wait.

---

## Global flags

| Flag | Env | Default | Effect |
|---|---|---|---|
| `--config <path>` | `KLEYA_CONFIG` | search order in [03-configuration.md](03-configuration.md) | Force a specific config file |
| `--provider <name>` | `KLEYA_PROVIDER` | `Config.default_provider` | Select installed `kleya-node-<name>` compute provider plugin (`PluginName`) |
| `--profile <p>` | `KLEYA_PROFILE` | unset | Optional pass-through provider profile context forwarded to the active compute plugin (never hardcoded to AWS in `kleya-core`) |
| `--region <r>` | `KLEYA_REGION` | unset | Optional pass-through provider region context forwarded to the active compute plugin |
| `-v` / `--verbose` | — | off | Repeatable: 1 → `debug`, 2+ → `trace` for `tracing-subscriber` |
| `--log-format text\|json` | `KLEYA_LOG_FORMAT` | `text` | Switch the `tracing-subscriber` layer |
| `--expected-account <id>` *(hidden)* | `KLEYA_EXPECTED_ACCOUNT` | unset | Internal local-terminal handoff guard pinning the verified provider scope across child `kleya node harness --pty` spawns |

Clap handles `-h` / `--help` and top-level `-V` / `--version` before setup. Flags take precedence over environment bindings.

### Capability and update environment variables

| Variable | Scope | Effect |
|---|---|---|
| `KLEYA_NO_COMPRESSION` | `kleya node exec`, `harness`, `copy` | When set to `1`, disable zstd level 1 stream compression on pipe-mode process streams and file copy transfers |
| `KLEYA_ALLOW_REVISION_MISMATCH` | `kleya launch`, `kleya connect`, `kleya node`, `kleya cap --node`, and the local `kleyad` that `kleya` starts | When set to `1`, permit operations against a paired `kleyad` or `kleya-noded` announcing a different build revision. `kleya node update` does not need it |
| `KLEYA_UPDATE_API_URL` | `kleya update`, `kleya cap`, `kleya node provider`, `kleya launch` | Override the HTTPS GitHub Releases API base URL for release, `blake3.sum` and [`SHA256SUMS`](cli/specs/02-capability-lifecycle.md#first-boot-digests) lookups |

Provider-specific environment variables (such as `KLEYA_AWS_ENDPOINT_URL`) are documented and read exclusively by `kleya-node-aws` (see [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md)). `kleya` links zero `iroh` and always routes mesh operations through `kleyad.sock` (auto-starting `kleyad` on demand and falling back to `/tmp/kleya-<uid>/` when `$HOME` paths exceed `SUN_LEN`). `kleya` discards the output of a `kleyad` that it starts. If that `kleyad` is not ready within 5 seconds, the command fails with `Io` (74). The error gives the exit status if `kleyad` has exited, and says to run `kleyad serve`, which prints the reason.

---

## Subcommands

```text
kleya daemon <status | stop | fingerprint>
kleya cap <list [--json] | enable <cap> | disable <cap> [--force] | update [<cap>]> [--node HANDLE]
kleya launch [--provider NAME] [--backend NAME] [--name NAME] [--instance-type TYPE] [--disk GIB]
             [--market spot|on-demand] [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap]
             [--enrollment secret|fingerprint] [--machine FILE] [--library LIBRARY | --no-library]
             [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]
             [--lease-mode strict|optimistic] [--site LABEL]] [--connect] [--preset NAME[=VARIABLE]]...
kleya list [--provider NAME] [--json]
kleya status [HANDLE...] [--json]
kleya connect HANDLE [--provider NAME] [--memory SIZE] [--ignore-readiness] [--preset NAME[=VARIABLE]]...
kleya terminate HANDLE [--provider NAME] [--yes] [--discard-unflushed]
kleya node provider <list [--json] | enable <provider> | disable <provider> | update [<provider>]>
kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
             [--space-access BUCKET/PREFIX]... [--account ID] [--dry-run] [--yes] [--json]
kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]... [--delete-space-bucket NAME]
             [--delete-enrollment-key] [--account ID] [--dry-run] [--yes] [--json]
kleya node <configure|apply|exec|harness|terminal|copy|enroll|update> HANDLE ...
kleya node revoke HANDLE [--spaces] [--json]
kleya library <check|use|run|attach|detach|status|creds> ...
kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
kleya creds <store|remove|approve|status> ...
kleya update [--check] [--yes|-y] [--version <V>] [--pre] [--json]
kleya config <show | path>
kleya completions <shell>
```

`kleya node` replaces `kleya remote` as the Nodes capability subcommand namespace, and `kleya node provider` manages out-of-process `kleya-node-<provider>` compute provider plugins locally. `kleya space` manages Spaces locally or across paired Nodes via `kleyad` and `kleya-spaced`. `kleya cap` lists, installs, enables, disables, or updates Tier 1 capability binaries locally or on a paired Node. `kleya update` replaces `kleya` and every other installed [release binary](cli/specs/02-capability-lifecycle.md#release-binaries), verified against the release's `blake3.sum`, without killing active `kleya-spaced` mounts. Third-party plugins are left unchanged. Legacy `--ssh` launch/connect flags and `kleya template` are removed.

### `kleya daemon` and `kleya cap`

`kleya daemon status`, `kleya daemon stop`, and `kleya daemon fingerprint` inspect, stop, and print the 64-hex composite `BLAKE3` host fingerprint of local `kleyad` without requiring cloud provider configuration. `kleya cap list|enable|disable|update [--node HANDLE]` manages local or remote Tier 1 capability binaries (`nodes`, `spaces`); see [`cli/specs/02-capability-lifecycle.md`](cli/specs/02-capability-lifecycle.md).

### `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate`

- `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`), waits for `Running`, enrolls over `kleya/core/1` via `kleyad`, optionally attaches a Space (`--space SPACE`), applies `--machine`, runs `--remote-job`, and opens a `kleya/node/1` shell on `--connect`. `--backend` names a [backend of the provider](nodes/specs/05-compute-provider-plugins.md#backends); without it the plugin uses its configured one. One that the plugin does not have is `ConfigInvalid` (2), and nothing is started. `kleya-node-aws` has only `ec2`. `--enrollment` defaults to the first mode of the backend, `secret` on EC2; `--enrollment fingerprint` avoids cloud secret delivery setup. Without `--shared-write`, the grant is limited to `--ws`, which defaults to `main`. `--shared-write` without `--space` is a usage error. `kleya node harness --space` takes the same `[--ws WS] [--shared-write]` with the same default, and [keeps a live grant](spaces/specs/04-mesh-and-credentials.md#what-a-grant-for-a-node-allows) that covers it. See [`06-launch-and-connect.md`](06-launch-and-connect.md) and [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md).
- `kleya launch` refuses a `--name` that a Node on this host or at the provider already has, with `ConfigInvalid` (2) and before it starts a Node. See [Names of Nodes](06-launch-and-connect.md#names-of-nodes).
- `kleya list [--provider NAME] [--json]` lists managed `ProviderNode` records of all backends from the selected compute plugin: ID, name, state, backend, size, market, scope, start and, if the provider ends the Node by itself, its end, with `-` for what is not known. `summary` is only in `--json`. A Node without a name at the provider gets the one of its local `HostBinding`. stderr names each backend that could not be read.
- Every `HANDLE` is an ID or an exact name, and never a pattern. See [Handle resolution](06-launch-and-connect.md#handle-resolution-connect-node-terminate).
- `kleya list` compares its answer with the paired `HostBinding` records of the same provider. For those that the answer lacks, stderr gets one line, with at most `LIST_MISSING_NODES_MAX` (10) names and the number of the others: `paired, but not in this answer: dev (123456789012/us-west-1). They are in another region or account, or were ended without kleya. 'kleya terminate NAME --provider aws' with the --region and --profile of its launch removes the record of one that is gone, and asks before it ends one that is not`. A `pending` or `revoked` record is never named. The line is left out if a backend could not be read, because a Node of that backend is not gone. stdout, `--json` and the exit code do not change.
- `kleya status [HANDLE...] [--json]` shows this host and all paired Nodes, with or without a provider: what needs attention, then disk, memory and load of this host, and on every host the Spaces and when access ends. It exits `0`, `1` for a problem, and `74` if there is none but something could not be asked. See [Status of all hosts](cli/specs/01-command-tree.md#status-of-all-hosts).
- `kleya connect HANDLE` opens an interactive `kleya/node/1` PTY login shell via `kleyad` (requires a local terminal).
- `kleya node exec` and `kleya connect` accept `--ignore-readiness` to examine a Node whose bootstrap has failed or is still running. See [Commands on a Node that is not ready](06-launch-and-connect.md#commands-on-a-node-that-is-not-ready).
- `kleya terminate HANDLE [--provider NAME] [--yes] [--discard-unflushed]` asks with the ID and the name of the Node, unmounts the Node's Spaces, then invokes `Terminate` on `kleya-node-<provider>` and removes the local `HostBinding` upon authoritative confirmation. If the machine is [gone](06-launch-and-connect.md#a-machine-that-is-gone), it only removes the `HostBinding`. stdout has `terminated: id=<id> name=<name>` or `gone: id=<id> name=<name>`. If a Space does not confirm that its edits are stored, it asks once more, for at most 60 seconds, before it terminates the Node. `--yes` skips the first question and `--discard-unflushed` the second. Refusal exits with `UserAborted` (10). See [Terminate](06-launch-and-connect.md#terminate).

### `kleya node` and `kleya space`

- `kleya node provider` manages `kleya-node-<provider>` plugins in `capabilities.bin_dir`. [`setup`](cli/specs/01-command-tree.md#provider-setup) makes what they need in the account of the operator, and `teardown` removes it, each after a plan and a question.
- `kleya connect`, `kleya node exec`, `kleya node harness` and `kleya node apply` accept `--memory SIZE`, for example `--memory 8GiB`. It limits [the memory of this session](nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) and replaces `memory` of the machine settings. A size that is not valid, or a Node that cannot limit memory, is refused (`2`) and nothing is started. `kleya node terminal` has no such option, because the terminal server can be running already.
- `kleya node exec`, `node harness`, `node terminal`, `node apply`, `kleya connect` and `kleya launch` accept `--preset NAME[=VARIABLE]`, once for each secret that the program gets as an environment variable. It means the same for each of them, and as for `kleya space creds sync` it needs a terminal for the consent, unless an [approval in advance](11-credentials-and-sso.md#approval-in-advance) covers the secret. See [Secrets for programs](11-credentials-and-sso.md#secrets-for-programs).
- `kleya launch` and `kleya node harness` accept `--site LABEL` only together with `--space`; without it they exit `2`.
- `kleya node <configure|apply|exec|harness|terminal|copy|enroll|update>` operates on paired Nodes over `kleyad` (`kleya/core/1` and `kleya/node/1`); bare-metal, macOS, and container Nodes enroll via `kleya node enroll HANDLE --endpoint ID --fingerprint HEX` without any cloud provider plugin.
- `kleya node exec` and `kleya node harness` accept `--detach`. The program then goes on as a [task](nodes/specs/07-tasks.md) without `kleya`, reads what `kleya` got on stdin, and stdout has only its ID. `kleya task` lists tasks, shows their output, and stops and removes them:

  ```text
  kleya task list [HANDLE...] [--json]
  kleya task log HANDLE ID [--follow]
  kleya task <stop | remove> HANDLE ID
  ```
- `kleya node update HANDLE [--core-binary FILE] [--binary FILE]` updates `kleyad`, waits up to four minutes for the Node to return on the new revision, then updates `kleya-noded`. See [`cli/specs/02-capability-lifecycle.md`](cli/specs/02-capability-lifecycle.md).
- `kleya node revoke HANDLE [--spaces] [--json]` revokes the Node on this host first and then tells the Node. It works when the Node is offline. On a terminal it then offers to end the Node's access to the Spaces configured on this host, and `--spaces` does that without a question. See [Node revocation](cli/specs/01-command-tree.md#node-revocation).
- `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).
- `kleya creds <store|remove|approve|status>` keeps secrets on this machine for programs on Nodes, allows in advance that they are sent to Nodes launched here, and says which Nodes got one. It needs no daemon and no plugin. See [Stored secrets](11-credentials-and-sso.md#stored-secrets).

  ```text
  kleya creds store NAME [--variable VARIABLE]
  kleya creds remove NAME
  kleya creds approve NAME... [--hours HOURS]
  kleya creds approve NAME... --library LIBRARY [--hours HOURS]
  kleya creds approve --end [NAME...]
  kleya creds status [NAME] [--json]
  kleya node exec HANDLE [--preset NAME[=VARIABLE]]... -- ARGV...
  kleya node harness HANDLE [--preset NAME[=VARIABLE]]... [--pty] [--space SPACE ...] -- ARGV...
  kleya node terminal HANDLE [--preset NAME[=VARIABLE]]... [--local-adapter FILE] -- ARGV...
  kleya node apply HANDLE FILE [--preset NAME[=VARIABLE]]...
  kleya space creds sync NAME --preset NAME[=VARIABLE]... [--ttl-hours HOURS] [--persist-s3] [--node HANDLE]
  ```
- `kleya library` checks a [Library](nodes/specs/06-library.md) of skills, MCP servers and plugins, uses it [on this machine](cli/specs/04-local-library.md) or in one project, attaches it to paired Nodes, compares and removes it, and sends the credentials of its servers. See [Library](cli/specs/01-command-tree.md#library).
- `kleya launch` attaches the Library of `--library`, or else `default_library`. `--no-library` attaches none. If the Library needs credentials, stderr names the `kleya library creds sync` command. See [Library of a launch](06-launch-and-connect.md#library-of-a-launch).

### `kleya update` (alias `upgrade`)

`kleya update [--check] [--yes|-y] [--version <V>] [--pre] [--json]` builds an `UpdatePlan` for `kleya` and every other installed [release binary](cli/specs/02-capability-lifecycle.md#release-binaries), and verifies all archives against `blake3.sum` over TLS 1.3 with `X25519MLKEM768` preferred first. It replaces nothing until every new binary is verified and has reported the target version. A release that lacks an installed binary is refused with `Io` (74). Active `kleya-spaced` mounts stay running on their mapped inodes (`stage-only`). See [`cli/specs/02-capability-lifecycle.md`](cli/specs/02-capability-lifecycle.md).

### `kleya config` and `kleya completions`

- `kleya config show` prints the loaded `Config` serialized as canonical TOML (`toml::to_string_pretty`).
- `kleya config path` prints the resolved config file path or `<defaults; no file loaded>`.
- `kleya completions <shell>` emits shell completions for `bash`, `zsh`, `fish`, `elvish`, or `powershell`.

---

## Exit codes

Single function `exit_code::code_for(&Error) -> i32` in [exit_code.rs](../crates/kleya-cli/src/exit_code.rs).

See the [complete status table](07-error-model.md#exit-code-mapping).

Any clap parse error exits 2 before `code_for` is reached. `kleya` prints clap's help, version and usage errors itself, through [output.rs](../crates/kleya-cli/src/output.rs). A usage error of a command line that can have a secret in it by mistake (`kleya creds`, `--preset`, `--variable`) shows only the usage and leaves out what was typed.

---

## Output conventions

- Kleya writes result payloads to stdout. Diagnostics, consent summaries, fingerprint guidance, and confirmation prompts go to stderr. Log format affects diagnostics only.
- `--log-format json` changes the formatter only. See [logging filters](architecture-principles.md#logging-shape).
- Confirmation prompts (`terminate`, `update`, `space unmount --discard` and `space quarantine delete` without `--yes`) write to **stderr** and read one line from stdin. Only trimmed `y` or `yes`, ignoring ASCII case, confirms. Blank input or EOF declines (`UserAborted`, 10). The second question of `terminate` and the question of `node revoke` are asked only when stdin and stderr are both terminals, have a time limit, and discard input typed before they appeared. Declining the latter keeps the exit code of the Node's own revocation.
- `kleya creds approve` asks like the second question of `terminate`: only when stdin and stderr are both terminals, with a time limit, and without input typed before. No option answers it. The approval that it stores replaces later questions, and only those about the secrets that it names, for programs or for the MCP servers that a Library had then.
- Errors are rendered via `tracing::error!(error = %e)` and the process exits with `code_for(&e)`.
- Every result line, prompt and diagnostic is escaped as described in [Text from other hosts](design-guidelines.md#text-from-other-hosts). List columns are separated by single tabs, and a value never contains a raw tab or line feed.
- Results, diagnostics, help and usage errors carry no color. Redirected and interactive output have the same bytes, except that help wraps at the terminal's width.
- If a result, prompt, help text or usage error cannot be written, for example because the reader of a pipe has exited, the command returns `Io` (74). The error says that the output was lost. A question that cannot be shown is never taken as answered. A command that changes several things completes them all before it returns that status, and a failure of the action itself takes precedence over it. A log line or progress hint on stderr that cannot be written is dropped and changes nothing else.
- Foreground `kleya node exec`, `kleya node harness`, `kleya library run`, and `kleya space exec` reserve stdout for child bytes and return child exit status (or `128 + signal`) directly. The first two return `77` in place of a status other than `0` and `75` if [memory ran out](nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) in the session.
- All structured `--json` subcommands emit versioned `{ "version": "1", ... }` JSON envelopes (`JsonList` or `JsonData`, matching `CliEnvelope`) on stdout while writing prompts, consent summaries, progress, and `tracing` diagnostics exclusively to stderr. `kleya creds status --json` emits one `CredsStatus` as `data`. `kleya list --json` emits `ProviderNode` items; `kleya status --json` emits `HostStatus` items, also when it exits `1` or `74`; `kleya cap list --json`, `kleya node provider list --json`, `kleya space ws list --json`, `kleya space artifact list --json`, `kleya space quarantine list --json`, `kleya space members --json`, and `kleya library attach --json`, `detach --json`, `use --json` and `status --json` emit `CliEnvelope` list items; and `kleya node revoke --json`, `kleya space status --json`, `kleya space store move --json`, `kleya space quarantine restore --json`, `kleya space verify-commit --json`, `kleya library check --json`, and `kleya update --json` emit `CliEnvelope` single-record `data` payloads.

---

## SIGINT handling

`main.rs` installs a SIGINT listener and routes a single `CancellationToken` into `dispatch::run`. It blocks SIGINT as its first step and unblocks it once the listener is there, so a SIGINT that comes while `kleya` still reads its command line is not lost and does not end the process by the signal: the command exits as for a later one. Help, a version and a usage error are printed without a listener, and SIGINT ends them by the signal.

SIGINT cancels active `node-provider/v1` child RPCs (sending a `cancel` request before closing stdin), `kleyad.sock` bus requests, `kleya-spaced` IPC calls, Node operations, and Space `exec` invocations cleanly without leaving orphaned temporary files or leaked root key material. In raw PTY mode Ctrl-C is forwarded as a keystroke to the remote child; external SIGINT still cancels the invocation.

`kleya connect`, `kleya node exec`, `node harness`, `node apply`, `node configure`, `node copy` and `node terminal` end within a second after SIGINT, wherever they wait: for `kleyad` to start, for the Node, for a stream or for a program. They exit `130` (`NodeWaitCancelled`), also if a program was running. If the Node has said by then that [memory ran out](nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) in the session, that line comes first. `kleya launch` does the same while it looks up its release, while the provider plugin settles backend and enrollment mode, while it waits for `kleyad` and, once the Node runs, for the Node to connect, to be ready and to be set up; the Node keeps running. `kleya` closes its session and does not wait for the Node, which ends the program (see [Cancellation](nodes/specs/03-process-io-and-terminals.md#pipe-and-pty-rules)). The terminal becomes raw only once the streams of the program are open, so until then Ctrl-C is a SIGINT. Two things can take longer: a provider plugin that looks up the handle or settles a launch gets 2 seconds to end, and a change of an access record that has begun is completed first. A question that the user declines returns `UserAborted` (10) as elsewhere, and so does SIGINT at a question of `--preset` or while a provider program gets the values. Once such a secret has begun to be sent, the Node can have got it, and its entry in the list of deliveries stays.

`kleya status` ends within a second after SIGINT with `130`, prints nothing on stdout unless it had begun to, and gives up its requests to all Nodes. It also ends if nobody reads what it prints.

SIGINT during `kleya task log` or `list` ends the command with `130` and changes nothing on the Node. A [task](nodes/specs/07-tasks.md) goes on until it ends or `kleya task stop` ends it. SIGINT during the start with `--detach` exits `130` and names the ID if the task may already run.

SIGINT does not interrupt the local step of `kleya node revoke`. During the notice to the Node it ends the wait, and the command exits `76` with the reason `interrupted`. While the command sees to the Spaces of the Node, SIGINT starts nothing new and keeps what is done (see [Spaces of the Node](cli/specs/01-command-tree.md#spaces-of-the-node)).

`kleya creds <store|remove|approve>` and `kleya space creds <sync|revoke>` exit `10` after SIGINT, wherever they wait: for a value or an answer, for another command that changes the stored secrets, for the key store of the root key, for a provider program, which ends with all that it has started, for macOS to ask whether `kleya` may read a value, for the worker or for `kleya-spaced`. A change in the Keychain that has begun is completed first. Once `sync` has begun to send, the receiver can have got the credentials. stderr then says so and names the command that wipes them there, and the entry in the [list of deliveries](11-credentials-and-sso.md#deliveries-of-stored-secrets) stays.

`kleya space attach` and a request to a Node or a provider plugin that no other paragraph here names also exit `10`. Every other `kleya space` command exits `130` (`NodeWaitCancelled`) after SIGINT, except `kleya space exec` once its program runs, which has the exit status of that. This holds also while it waits for the first answer of a `kleya-spaced` that runs and does not answer, for the next daemon after an unmount, or for the user of a key store. `op` is then ended, and the modes of the terminal are restored. Nothing is left half done: before the daemon has a request that changes something, nothing was changed, and after that the daemon completes it as a whole, which stderr says. `kleya space store move` tells the daemon to give up the move, also one that still waits for an unmount, and waits at most `INTERRUPT_ANSWER_TIMEOUT` (2 s) for the answer. `kleya cap list --node` and `kleya cap disable --node` exit `130` too, and a Node that has the request to disable completes it.

SIGINT during `kleya library attach` or `detach` ends the wait and exits `130`. No further Node is changed, and a Node that has received the whole request completes it. The same holds while `kleya launch` attaches a Library. stderr then names the commands that go on.

`kleya library creds sync` exits `10` after SIGINT at a question, and nothing was sent. While it or `creds revoke` waits for the Node, SIGINT exits `130`. If `sync` has begun to send, the Node can have the credentials. stderr then says so and names the command that wipes them there.

SIGINT during `kleya library use` changes nothing if no file was written yet, and ends the search of a history or a question about secrets. Otherwise the change is completed first. Both exit `130`.

SIGINT at the first question of `kleya terminate` declines it (`10`). At the second question, or while the Spaces unmount, it ends the command with `130` and the Node is not terminated.

SIGINT while `kleya space mount`, `space unmount`, `space daemon stop`, `space ws attach`, `space ws flush`, `space ws release` or `cap disable spaces` waits for `kleya-spaced` ends only the wait, with `130`. For `mount` this holds once the attach was sent. The daemon goes on, and stderr says with what. `cap disable` then leaves the Space registered.

`kleya space revoke`, `kleya space rotate-keys` and `kleya space recover --lost-record` wait for `kleya-spaced worker` once it has been asked to write the access record. If the record was stored, they save the local copy, skip telling the hosts and exit `1`. If it is not known whether the record is or will be in force, they exit `74` and say so. Otherwise they exit `130` with nothing changed.

---

## Assumptions and open questions

**Assumptions**

- A TTY is available for interactive confirm and consent prompts. There is no `--no-confirm` global flag; per-command `--yes` is the documented escape hatch. It never accepts the loss of data by itself; `kleya terminate --discard-unflushed` and `kleya space unmount --discard` do that.
- The operator's argv parser is GNU-compatible — `--flag=value` and `--flag value` are equivalent everywhere clap accepts them.

**Decisions**

- *Stable exit-code mapping.* **Stable categories group related variants.** Operators and agents script against these codes; reassigning a code is a breaking change.
- *`Cmd::Config Show` round-trips through `toml::to_string_pretty`.* **`kleya config show` always prints TOML regardless of source format.** YAML/JSON/JSONC inputs are normalised to canonical TOML for human review.

**Open questions**

- (None at this stage.)

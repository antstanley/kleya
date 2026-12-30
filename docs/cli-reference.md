# CLI Reference

Every command of `kleya`, with its options, output and [exit codes](#exit-codes). At the end are the [programs that `kleya` starts for you](#companion-daemon-and-helper-binaries). If you are new to Kleya, read [Getting Started](getting-started.md) first. `kleya <COMMAND> --help` prints the options too.

## Global flags (`kleya`)

You can give these to every command. They count more than environment variables and the configuration file.

| Flag | Environment variable | Default | Description |
|---|---|---|---|
| `--config <PATH>` | `KLEYA_CONFIG` | Search order (`~/.config/kleya/config.{toml,yaml,yml,json,jsonc}`) | Load an explicit config file instead of searching |
| `--profile <PROFILE>` | `KLEYA_PROFILE` | Unset | Profile of the provider, for example of the AWS CLI |
| `--region <REGION>` | `KLEYA_REGION` | Unset | Region of the provider |
| `--provider <PROVIDER>` | `KLEYA_PROVIDER` | `default_provider` in config | Provider of the Nodes, such as `aws` |
| `-v`, `--verbose` | — | Off (`info`) | Repeatable: `-v` enables `debug`, `-vv` enables `trace` on stderr (`RUST_LOG` overrides) |
| `--log-format <FORMAT>` | `KLEYA_LOG_FORMAT` | `text` | Diagnostic formatter on stderr: `text` or `json` |
| `--expected-account <ID>` *(hidden)* | `KLEYA_EXPECTED_ACCOUNT` | Unset | Only for `kleya` itself, when it starts a [terminal](nodes.md#external-terminals-terminaladapter) |
| `-h`, `--help` | — | — | Print help (works before configuration or provider setup) |
| `-V`, `--version` | — | — | Print version |

### Stream & `--json` output contract

- **Stdout:** Result payloads only (tables, lines, child stdout, or versioned JSON envelopes).
- **Stderr:** Diagnostics (`tracing`), confirmation prompts (`[y/N]`), session consent prompts, and progress hints.
- **`--json` envelopes:** Every `--json` subcommand prints a single versioned JSON document on stdout (`"version": "1"`):
  - List commands (`list --json`, `status --json`, `cap list --json`, `node provider list --json`, `space ws list --json`, `space artifact list --json`, `space quarantine list --json`, `space members --json`, `task list --json`, `library use --json`, `library attach --json`, `library detach --json`, `library status --json`) emit `{"version": "1", "items": [...]}` (including when empty).
  - Single-object commands (`node revoke --json`, `space status --json`, `space verify-commit --json`, `creds status --json`, `library check --json`, `update --check --json`) emit `{"version": "1", "data": {...}}`.
- **Control characters are shown, not sent to your terminal.** Names, reasons and paths can come from a Node, a plugin or a bucket. In everything `kleya` prints, a line feed, carriage return or tab in such a value appears as `\n`, `\r` or `\t`, and other control characters and bidirectional controls as `\u001b` and the like. A list row therefore always has the same number of columns. Text in any language is printed as it is.
- **Use `--json` for exact values.** Text output is for reading. JSON output escapes the same characters, and a parser restores them.
- **Raw output:** `kleya connect`, `node exec`, `node harness`, the steps of `node apply`, `library run`, and `space exec` pass the program's bytes through unchanged, including control sequences. If you do not trust the program, redirect its output to a file. `completions` and `config show` are not escaped either.
- **No color:** Results, logs, help and usage errors have none, on a terminal and in a pipe.
- **Output that cannot be written** ends the command with exit `74`, for example `kleya config show | true`. What the command changed stays changed. The same holds for lost output of `node exec`, `node harness` and `connect`, unless the remote program itself failed: then its status is returned. A lost log line or progress hint on stderr does not.

---

## `kleya daemon`

Inspect, stop, or print the host fingerprint of local `kleyad`. Requires no compute provider plugin.

### `kleya daemon status`

Prints `running endpoint=<64-HEX> revision=<REV> capabilities=<N>` if local `kleyad` is reachable, or `stopped`.

### `kleya daemon stop`

Sends `SIGTERM` to local `kleyad` and waits up to 5 seconds for shutdown. On a Node, where the daemons use `/run/kleya`, it stops nothing and exits `2`: `kleyad` is a systemd service there, and the Node could no longer be reached. `sudo systemctl restart kleyad` restarts it.

### `kleya daemon fingerprint`

Prints the host's 64-hex composite BLAKE3 fingerprint (`kleya 2026-12-21 host fingerprint v3`) over its durable `Ed25519` + `ML-DSA-65` keys.

---

## `kleya cap`

Manage Tier 1 capability daemons (`nodes` → `kleya-noded`, `spaces` → `kleya-spaced`, or `<cap>` → `kleya-<cap>d`) locally or on a paired remote Node.

### `kleya cap list`

```text
kleya cap list [--node <HANDLE>] [--json]
```

| Flag | Default | Description |
|---|---|---|
| `--node <HANDLE>` | Local host | Query a paired remote Node over `kleya/core/1` |
| `--json` | Off | Emit `JsonList<CapabilityStatus>` (`capability`, `installed`, `enabled`, `running`, `binary_path`, `revision`, `alpn`, `control_socket`) |

### `kleya cap enable`

```text
kleya cap enable <CAPABILITY> [--node <HANDLE>]
```

Locally, installs the capability's daemon from the release of `kleya`'s own version, unless the one in `bin_dir` reports that version already. The output says `installed`, `replaced` or `already at <version>`. The archive is verified against `blake3.sum`, and the new binary must report its version before it is put in place. A missing `bin_dir` is created with mode `0700`. A third-party `kleya-<cap>d` is only trust-checked if it is present, and exits `2` if it is not, because Kleya does not publish it.

With `--node`, pushes the binary from `bin_dir` if it is trusted and built for the Node's operating system, and enables the capability unit on the remote Node (`RestartUnit` for `nodes`, `StageOnly` for `spaces`). Otherwise it only enables the capability, and says on stderr that no binary was pushed and why. A unit that is enabled and runs is left as it is. `kleyad` on a launched Node may [only restart units](nodes.md#letting-kleyad-restart-services), so enabling one that is disabled exits `74` and names the command to run on the Node. `spaces` has no unit of its own to enable: once `kleya-spaced` is on the Node, Spaces mounted from then on use it. Mounted ones keep the previous one until you mount them again.

### `kleya cap disable`

```text
kleya cap disable <CAPABILITY> [--node <HANDLE>] [--force]
```

Stops and disables a capability without deleting user data. `spaces` unmounts each local Space first. One that cannot be unmounted, for example because it is busy, stops the command and stays enabled. Ctrl-C while a Space is unmounted exits `130`: that Space is still unmounted, and `spaces` stays enabled. With `--node`, a launched Node refuses the change with exit `74`, and the message names the command to run on the Node, or for `spaces` the units of its Spaces.

| Flag | Default | Description |
|---|---|---|
| `--node <HANDLE>` | Local host | Disable on a paired remote Node |
| `--force` | Off | Force stop locally even if active Space leases cannot flush |

### `kleya cap update`

```text
kleya cap update [<CAPABILITY>] [--node <HANDLE>]
```

Does the same as `kleya cap enable` for one capability, or for all in `capabilities.enabled` when `<CAPABILITY>` is omitted, locally or on `--node <HANDLE>`. It reports an update only for a binary it replaced or pushed. Naming a third-party capability exits `2`; without a name, third-party ones are skipped with a note on stderr. With `--node`, a missing, untrusted or unsuitable local binary exits `2` and nothing is sent.

---

## Top-level Node lifecycle commands

### `kleya launch`

Starts a machine at your provider, pairs with it and waits until it is ready. With options, it also opens a Space on it, applies machine settings, attaches a [Library](library.md#attach-it-at-launch), runs a job and opens a shell.

```text
kleya launch [--backend <NAME>] [--name <NAME>] [--instance-type <TYPE>] [--disk <GIB>]
             [--market spot|on-demand] [--connect] [--wait-bootstrap] [--no-wait-bootstrap] [--dry-run]
             [--enrollment secret|fingerprint] [--machine <FILE>] [--library <LIBRARY> | --no-library]
             [--remote-job <FILE>] [--space <SPACE> [--ws <WS>] [--shared-write] [--lease-mode strict|optimistic]
             [--site <LABEL>]] [--preset <NAME[=VARIABLE]>]...
```

| Flag | Default | Description |
|---|---|---|
| `--backend <NAME>` | Provider default (`ec2` on AWS) | How the provider runs the Node. `kleya node provider list` names the backends of each plugin. `kleya-node-aws` has only `ec2`; any other name exits `2` and starts nothing |
| `--name <NAME>` | Auto-generated (`kleya-<8-hex>`) | Node name (`^[a-z0-9][a-z0-9-]{0,62}$`). On AWS not one that looks like an instance ID (`i-0abc`). It must be [free](#names-of-nodes) |
| `--instance-type <TYPE>` | Provider default (`m8g.xlarge` on AWS) | Override compute instance type |
| `--disk <GIB>` | Provider default (100 on AWS) | Size of the root disk in GiB. On AWS 8 to 16,384, and not smaller than the AMI |
| `--market <MARKET>` | Provider default (`spot` on AWS) | `spot` or `on-demand` |
| `--connect` | Off | Open an interactive PTY login shell after bootstrap, with `--space` in the workspace (requires a local TTY) |
| `--wait-bootstrap` | Off | Has no effect: a launch waits until the Node is ready anyway, and with `--enrollment fingerprint` it never does. It cannot be combined with `--no-wait-bootstrap` |
| `--no-wait-bootstrap` | Off | Return immediately after compute state reaches `running` (cannot be combined with `--wait-bootstrap`, `--connect`, `--space`, `--machine`, `--library`, or `--remote-job`) |
| `--dry-run` | Off | Print one launch plan summary line on stdout without provisioning |
| `--enrollment <MODE>` | Backend default (`secret` on AWS) | `secret` (workload KMS/secret delivery) or `fingerprint` (out-of-band BLAKE3 fingerprint verification) |
| `--machine <FILE>` | Unset | Apply a `RemoteMachine` JSON document (<= 1 MiB) after readiness |
| `--library <LIBRARY>` | [`default_library`](configuration.md#full-annotated-configtoml) | Attach this [Library](library.md#attach-it-at-launch) after `--machine`. A name in `~/.config/kleya/libraries/`, or a path that contains a `/`. It is checked before anything is started |
| `--no-library` | Off | Attach none, whatever `default_library` says |
| `--remote-job <FILE>` | Unset | Run a `RemoteJob` JSON document (<= 64 KiB; optional script <= 1 MiB) after `--machine` and the Library |
| `--space <SPACE>` | Unset | Attach a configured Space to the launched Node and mount it at `~/space/<SPACE>` in a single pass (also enables `"spaces"` on first boot) |
| `--ws <WS>` | `main` (requires `--space`) | Workspace to attach inside `--space`. The Node can change no other |
| `--shared-write` | Off (requires `--space`) | Do not limit the Node to one workspace, but let it change [the whole Space](spaces.md#what-a-node-may-change), including the branches, artifacts and `shared/` of all hosts |
| `--lease-mode <MODE>` | `strict` (requires `--space`) | Offline lease mode for the attached Space workspace: `strict` or `optimistic` |
| `--site <LABEL>` | Unset (requires `--space`) | Site of the Node for [rules about sources](spaces.md#choosing-sources-yourself) |
| `--preset <NAME[=VARIABLE]>` | Unset (requires `--remote-job` or `--connect`) | Give the job and the shell a [secret](#secrets-for-the-program---preset). Repeatable. Asks once the provider has checked the launch and before anything is started, and not at all with `--dry-run`. Not with `--enrollment fingerprint` |

#### Names of Nodes

A name has 1 to 63 lower-case letters, digits and hyphens, and does not begin with a hyphen. It belongs to one Node. `kleya launch` starts nothing and exits `2` if the name is taken, also with `--dry-run`:

- on this host, by a Node of any provider, account and region, by one that you revoked, or by one that you enrolled by hand
- at the provider, in the account and region of the launch, by a Node that has not ended. Another host can have started it

If a backend of the provider cannot be read, the launch goes on, and stderr says that a Node there can have the name too.

Choose another name. If the Node on this host is gone, [`kleya terminate`](#kleya-terminate) removes its record, and the name is free again. A launch that failed after its Node was started keeps the name, because that Node can still run.

If two launches on one host ask for the same name at the same moment, the first Node gets it. The other is known only by its ID, which stderr says and which `ready:` shows in place of the name. On two hosts, both Nodes get the name, and each host means its own by it.

stderr has one line for each stage and says at least once a minute what the launch waits for. stdout has the result:

| Launch | stdout |
|---|---|
| Waited until the Node was ready | `ready: id=<id> name=<name>`, then `connect with: kleya connect <name>` unless `--connect` is given |
| `--no-wait-bootstrap` | `running: id=<id> name=<name>`, then `connect with: kleya connect <name>` |
| `--enrollment fingerprint` | `running: id=<id> name=<name>` |

If you gave `--config`, `--profile` or `--region`, also by a variable, every command that `kleya` proposes for this machine repeats it, for example `connect with: kleya --region eu-west-1 connect dev`.

`ready:` is printed before the Space, the machine settings, the Library and the job, so it stays if one of them fails. If the Library was not attached, stderr names the commands that do this and every other step that was left out, with the `--config`, `--profile` and `--region` of the launch. If the bootstrap has failed, the launch ends with `8` without waiting any longer. If `kleyad` or `kleya-noded` on the Node has another revision, it ends with `74`. The Node keeps running.

### `kleya list`

```text
kleya list [--json]
```

Lists Kleya-managed Nodes from the active compute provider plugin, of all its backends. Each line has, separated by tabs: ID, name, state, backend, size, market, scope, start, and end if the provider ends the Node by itself. `-` stands for what is not known. A Node without a name at the provider is shown with its name on this host. If a backend could not be read, stderr names it and its Nodes are missing.

With `--json`, emits `JsonList<ProviderNode>` (`provider`, `scope`, `node_id`, `name`, `backend`, `node_kind`, `state`, `managed`, `instance_type`, `market`, `started_at`, `expires_at`, `summary`).

If paired Nodes of that provider are missing from the answer, stderr names up to 10 of them. They are in another region or account, or were ended without `kleya`. This is left out if a backend could not be read.

### `kleya status`

```text
kleya status [HANDLE...] [--json]
```

Shows how this host and all paired Nodes are now, or only the Nodes named. It needs no provider and no cloud login, and changes nothing. On a Node it shows that Node.

| Line | Columns after the first |
|---|---|
| `problem` | Host, and what needs attention with the command that helps |
| `unknown` | Host, and what could not be asked and why |
| `host` | Host, `ok`, `problem` or `unknown`, disk used, memory used, load and processors, and `-`. Disk, memory and load are those of this host only |
| `space` | Host, Space, how long the access lasts, and the workspaces with their state. `ended` means that the access has ended and edits may still be on the host, `stopped` that only a local store is there and no daemon |

`-` is a value that is not known or does not apply. The lines come in this order, with this host first.

These are problems:

| `kind` in `--json` | When |
|---|---|
| `disk` | Less than 10 % and less than 20 GiB of the volume of the home directory or of `/tmp` is free |
| `memory` | On Linux, less than 10 % is free. A lower limit of a container or service counts |
| `access-ends` | Access to a Space ends within two hours, or has ended |
| `bucket` | A Space has heard nothing complete from its bucket for five minutes, and reports an error or misses commits |
| `edits` | Edits are not stored: a workspace is `failing`, `paused`, `fenced` or `suspended`, shared data is `failing`, edits are in quarantine and not restored, or a Space without access may have some |
| `mount` | A Space is not mounted where it was, or a mount hangs |
| `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya` and refuses commands |
| `nodes-stopped` | `kleya-noded` does not run on the Node |

| Exit code | Meaning |
|---|---|
| `0` | Everything was asked, and nothing needs attention |
| `1` | At least one problem, even if something else could not be asked |
| `2` | A Node that was named is revoked |
| `3` | A Node that was named is not paired |
| `74` | No problem was found, but at least one thing is unknown. Also if the output cannot be written |
| `130` | Interrupted. Nothing is printed, unless printing had begun |

Each Node has 15 seconds, and 16 are asked at the same time. After three seconds, stderr names those that have not answered.

With `--json`, emits `JsonList<HostStatus>`, also with `1` and `74`. Each item has `host`, `is_this_host`, `state`, `problems` (`kind`, `text` and, for a Space, `space`), `unknown` and `spaces`, and if known `host_id`, `kleyad_revision`, `noded_revision` and `health`. A machine that you have paired under several names has one item, with the others in `other_names`. Decide by `state` and `kind`; the texts can change.

### `kleya connect`

```text
kleya connect <HANDLE> [--memory <SIZE>] [--ignore-readiness] [--preset <NAME[=VARIABLE]>]...
```

Opens an interactive `kleya/node/1` PTY login shell on a paired Node over `kleyad` (requires a local TTY). Returns the remote shell's exit code. Resolves local paired bindings first (no compute plugin required for bare-metal/macOS Nodes). `--ignore-readiness` opens the shell also on a Node whose [bootstrap has failed or still runs](nodes.md#a-node-that-is-not-ready).

`--memory <SIZE>` limits the memory of this session, for example `8GiB` or `512MiB` (from `64MiB` to `16384GiB`), in place of [the usual part](nodes.md#memory). `node apply`, `node exec` and `node harness` have it too. A Node that cannot limit memory refuses it with exit code `2` and starts nothing.

#### Secrets for the program (`--preset`)

`--preset <NAME[=VARIABLE]>` gives the shell a [stored secret or session preset](credentials.md#secrets-for-one-program) as an environment variable. `node apply`, `node exec`, `node harness`, `node terminal` and `launch` have it too. Repeat it for each secret, up to 16. `NAME=VARIABLE` uses another variable, not for `aws`, `azure` and `git`. `kleya` asks on the terminal before it sends anything.

| Exit | When |
|---|---|
| `2` | A secret is missing or not allowed, two of them set the same variable or are both the login of an agent, or they are larger than 32 KiB together. Nothing was sent |
| `10` | You declined or interrupted the question, or there is no terminal to ask on. Nothing was sent |
| `74` | The Node has another version, or did not take the secrets, or they waited there for more than a minute. No program was started |

### `kleya terminate`

```text
kleya terminate <HANDLE> [--provider <NAME>] [--yes] [--discard-unflushed]
```

Asks on stderr, unmounts the Spaces on the Node, terminates it through the compute provider plugin and removes the local `HostBinding`. Then it names the [stored secrets](credentials.md#stored-secrets) that the Node had got, because these work on. `<HANDLE>` is a name on this host, the ID at the provider, or the exact name there. `*` and `?` stand for themselves. If several Nodes have the name, the command exits `4` and names their IDs. If the provider could not read one of its backends, a name that only the provider knows exits [`70`](troubleshooting.md#not-certain-which-node-is-called-exit-70): use the ID. A Node that has ended has no name any more, although AWS shows it for about an hour. Its ID still finds it.

stdout has one line, `terminated: id=<id> name=<name>`.

The question shows the ID and the name of the Node as the provider knows it:

```text
terminate 'dev' (i-0123456789abcdef0)? [y/N]
```

**If the machine does not exist any more**, for example because AWS took a spot instance back, the command removes the record on this host instead. The name is then free again:

```text
i-0123456789abcdef0 does not exist any more in 123456789012/eu-west-1. Remove the record of 'dev' from this host? [y/N] y
gone: id=i-0123456789abcdef0 name=dev
```

The record holds the key to the Node, so it goes only if the provider looked in the account and region of the launch, and if it is at least 10 minutes old. Otherwise the record stays, and stderr [says why](troubleshooting.md#kleya-terminate-keeps-the-record-of-a-node-exit-3). Use the `--region` and `--profile` of the launch.

| Flag | Default | Description |
|---|---|---|
| `--provider <NAME>` | Configured provider | Compute provider plugin to use |
| `--yes` | Off | Do not ask whether to terminate this Node, or to remove the record of one that is gone |
| `--discard-unflushed` | Off | Terminate even if edits on the Node may not be stored |

Commits and artifacts are stored as well. What [stays on the Node](spaces.md#what-stays-on-a-host), such as stashes, is lost. `kleya` names it on stderr and goes on.

If a Space does not confirm within 35 seconds that its edits are stored, `kleya` names it with the reason and asks a second time, also with `--yes`. This includes a Space whose daemon crashed or was restarted with unstored edits: attach it again, and then unmount it. It also includes a Space with edits in [quarantine](spaces.md#epoch-fencing-exitcode75--wsquarantine), which only the Node can show: copy what you need first. A Node that is offline or revoked cannot confirm anything, so every Space configured on this host is then named. No answer within 60 seconds means no.

| Exit | When |
|---|---|
| `0` | The Node was terminated, or was gone and its record is removed |
| `2` | This host knows the Node from another provider. The message names the `--provider` to add. |
| `3` | No Node has this ID or exactly this name. stderr says so if the only one with the name has ended. Also if this host has a record that stays, with the reason |
| `4` | Several Nodes have this name. Use an ID from the message |
| `9` | Kleya does not manage the machine |
| `10` | You declined, did not answer in time, interrupted the first question, or there is no terminal to ask on. The Node keeps running |
| `70` | The provider [did not answer](troubleshooting.md#a-handle-finds-no-node-exit-3-or-70) whether the handle is an ID, [could not read a backend](troubleshooting.md#not-certain-which-node-is-called-exit-70) while it looked for a name, or refused something |
| `130` | Interrupted later. The Node keeps running |

After a no, let a long flush finish, or end the programs that use the mount on the Node, and repeat the command. `kleya space attach` attaches a Space again that was already unmounted. Add `--discard-unflushed` only if the edits may be lost.

---

## `kleya node`

Works on paired Nodes, and manages the plugins that start machines.

### `kleya node provider`

Installs, lists and updates the plugins with which `kleya` starts machines, such as `kleya-node-aws`.

```text
kleya node provider list [--json]
kleya node provider enable <PROVIDER>
kleya node provider disable <PROVIDER>
kleya node provider update [<PROVIDER>]
```

- `list --json` emits `JsonList<ProviderPluginStatus>` (`provider`, `binary_path`, `protocol`, `version`, `enrollment_modes`, `backends`). A plugin that gives no valid answer is left out, and stderr says why.
- `enable` treats `kleya-node-<provider>` as [`kleya cap enable`](#kleya-cap-enable) treats a local capability daemon, then calls `describe-provider`. Only `aws` is published by Kleya. Any other provider must be in `bin_dir` already, or the command exits `2`.
- `disable` prints removal instructions without modifying cloud resources.
- `update` brings `kleya-node-aws` to the version of `kleya`. Naming a third-party provider exits `2`. Without `<PROVIDER>`, third-party plugins are skipped with a note on stderr.

### `kleya node provider setup`

Make what Nodes need in your cloud account, after showing the plan and asking. See [AWS Setup](aws-setup.md).

```bash
kleya node provider setup <PROVIDER> [--backend <NAME>]... [--space <NAME>]... [--space-region <REGION>]
                          [--space-access <BUCKET/PREFIX>]... [--account <ID>] [--dry-run] [--yes] [--json]
```

| Flag | Default | Description |
|---|---|---|
| `--backend <NAME>` | The provider's default (`ec2` for `aws`) | Compute backend to set up. Repeat it for several |
| `--space <NAME>` | None | Make the [bucket for Spaces](aws-setup.md#storage-for-spaces) if it is missing, and give every Node of the region access to the prefix `<NAME>/` in it. Repeat it for several |
| `--space-region <REGION>` | The region of the Nodes | Where that bucket is made. Needs `--space` |
| `--space-access <BUCKET/PREFIX>` | None | Give every Node of the region access to a prefix of a bucket that exists already. Repeat it for several |
| `--account <ID>` | `account_id` in `[providers.<name>]` | Refuse to work in any other account |
| `--dry-run` | Off | Print the plan on stdout and change nothing |
| `--yes` | Off | Apply the plan without asking. Needs `--account` or `account_id` |
| `--json` | Off | Emit `JsonData<SetupReport>` (`direction`, `dry_run`, `result`, `plan`, `outcomes`) |

- `--region` and `--profile` choose where and as whom.
- The plan and the progress go to stderr. If a step fails, the ones before it stay, and running the command again does the rest.
- `result` is `planned`, `done`, `conflict`, `declined`, `failed` or `cancelled`. `outcomes` has one entry for each step that changes something: `done`, `failed`, `not-started`, or `pending` if its end is not known. After an error without a plan, stdout is empty.
- Exits: `0` everything is in place, `2` a conflict, another account, or nobody to ask, `10` declined, `70` the provider refused a step, `6` a step took too long, `130` interrupted.

### `kleya node provider teardown`

Remove what a setup made, after showing the plan and asking. See [Remove everything](aws-setup.md#remove-everything).

```bash
kleya node provider teardown <PROVIDER> [--delete-space-bucket <NAME>] [--delete-enrollment-key]
                          [--account <ID>] [--dry-run] [--yes] [--json]
kleya node provider teardown <PROVIDER> --space-access <BUCKET/PREFIX>...
                          [--account <ID>] [--dry-run] [--yes] [--json]
```

| Flag | Default | Description |
|---|---|---|
| `--space-access <BUCKET/PREFIX>` | None | Take only this access from every Node of the region, also while Nodes run, and remove nothing else. Repeat it for several. Not together with the two `--delete-*` flags |
| `--delete-space-bucket <NAME>` | Off | Also delete the bucket for Spaces, if it holds no object, version or unfinished upload |
| `--delete-enrollment-key` | Off | Also schedule the deletion of the enrollment key in 30 days, and delete its alias |
| `--account <ID>` | `account_id` in `[providers.<name>]` | Refuse to work in any other account |
| `--dry-run` | Off | Print the plan on stdout and change nothing |
| `--yes` | Off | Apply the plan without asking. Needs `--account` or `account_id`, and stands for neither `--delete-*` flag |
| `--json` | Off | Emit `JsonData<SetupReport>`, with `direction` `teardown` |

- It exits `2` and names the Nodes while the region has any that are not terminated, and likewise instances that Kleya did not start but that use the instance profile of the Nodes.
- What stays is named at the end with its cost, and so is the command that brings everything back.
- Output, results and exits are otherwise those of [`setup`](#kleya-node-provider-setup).

### `kleya node configure`

```text
kleya node configure <HANDLE> <FILE>
```

Atomically replaces the Node's persistent `RemoteMachine` JSON configuration (`<= 1 MiB`).

### `kleya node apply`

```text
kleya node apply <HANDLE> <FILE> [--memory <SIZE>] [--preset <NAME[=VARIABLE]>]...
```

Snapshots and executes a local `RemoteJob` JSON file (`<= 64 KiB`) and its optional sibling Bash script (`<= 1 MiB`), streaming each step's stdout and stderr separately. Returns the job's exit status. All steps share the limit of `--memory`, and each gets the [secrets](#secrets-for-the-program---preset) of `--preset`.

### `kleya node exec`

```text
kleya node exec <HANDLE> [--memory <SIZE>] [--ignore-readiness] [--preset <NAME[=VARIABLE]>]... -- <ARGV>...
```

Runs a single program (`1..=256` literal arguments) on the Node with separate stdin, stdout, and stderr (zstd-compressed unless `KLEYA_NO_COMPRESSION=1`). Returns the child's exit code. `--preset` gives the program a [secret](#secrets-for-the-program---preset). `--ignore-readiness` runs it also on a Node whose [bootstrap has failed or still runs](nodes.md#a-node-that-is-not-ready).

### `kleya node harness`

```text
kleya node harness <HANDLE> [--pty] [--space <SPACE> [--ws <WS>] [--shared-write] [--site <LABEL>]]
                   [--memory <SIZE>] [--preset <NAME[=VARIABLE]>]... -- <ARGV>...
```

Supervises a coding harness on a Node until it exits or disconnects. Returns the child's exit code.

| Flag | Default | Description |
|---|---|---|
| `--pty` | Off (pipe mode, zstd) | Allocate a remote PTY with merged output, raw local terminal, and SIGWINCH resize (requires local TTY) |
| `--memory <SIZE>` | [Usual part](nodes.md#memory) | Memory that the harness may use with everything it starts, for example `8GiB` |
| `--preset <NAME[=VARIABLE]>` | Unset | Give the harness a [secret](#secrets-for-the-program---preset), whatever the Space has for that variable. Repeatable |
| `--space <SPACE>` | Unset | Attach and mount `<SPACE>`, and start the harness [in the workspace](spaces.md#programs-in-a-workspace). If the Node has a live grant that allows what you ask for, it keeps it, and stderr says what it allows and when it ends. Otherwise it gets a new one for 24 hours. A workspace that the Node holds keeps its lease mode; any other is `strict`. The program is not stopped if the [workspace is lost](spaces.md#programs-in-a-workspace-that-was-lost) |
| `--ws <WS>` | `main` (requires `--space`) | Workspace to attach inside `--space`. A new grant lets the Node change no other |
| `--shared-write` | Off (requires `--space`) | Do not limit the Node to one workspace, but let it change [the whole Space](spaces.md#what-a-node-may-change), including the branches, artifacts and `shared/` of all hosts |
| `--site <LABEL>` | Unset (requires `--space`) | Site of the Node for [rules about sources](spaces.md#choosing-sources-yourself) |

### `--detach`

```text
kleya node exec <HANDLE> --detach [--memory <SIZE>] -- <ARGV>... < INPUT
kleya node harness <HANDLE> --detach [--memory <SIZE>] -- <ARGV>... < PROMPT
```

Starts the program as a [task](nodes.md#agents-that-go-on-without-you), which goes on without `kleya`. Reads stdin to its end (at most 1 MiB; nothing from a terminal), and prints only the ID of the task on stdout, once the program runs. [`kleya task`](#kleya-task) does the rest.

| Exit code | Meaning |
|---|---|
| `2` | `--pty`, `--ignore-readiness`, `--space` or `--preset` is there too, stdin or the command is too long, 32 tasks run already, or the Node cannot run tasks. Nothing was started |
| `8` | The Node is not ready. Nothing was started |
| `74` | The program cannot be started, or the connection was lost. If stderr says that the task may run, look with `kleya task list` before you repeat the command |
| `130` | Ctrl-C. stderr names the task if it may run |

### `kleya node terminal`

```text
kleya node terminal <HANDLE> [--local-adapter <FILE>] [--preset <NAME[=VARIABLE]>]... -- <ARGV>...
```

Launches a remote terminal session using the `TerminalAdapter` configured in `RemoteMachine`, or launches a local desktop terminal via `--local-adapter <FILE>` (`<= 64 KiB`), printing the created session reference on stdout. `--preset` gives the adapter on the Node a [secret](#secrets-for-the-program---preset), and [it depends on the adapter](nodes.md#remote-terminal-adapter-configured-in-remotemachine) whether the program gets it. With `--local-adapter`, the command in the new terminal asks and sends.

### `kleya node enroll`

```text
kleya node enroll <HANDLE> --fingerprint <HEX> [--endpoint <HEX>] [--node-kind <KIND>]
```

Pairs a cloud Node launched with `--enrollment fingerprint` (or switches a pending launch to manual mode), or enrolls a bare-metal, macOS, or container Node directly.

| Flag | Default | Description |
|---|---|---|
| `--fingerprint <HEX>` | Required | Full 64-hex composite BLAKE3 host fingerprint obtained out-of-band |
| `--endpoint <HEX>` | Unset (required when no pending launch exists) | Explicit 64-hex `iroh::EndpointId` of the target Node. If the handle is already paired with another one, the command exits `2`: a machine that was installed again needs a new handle |
| `--node-kind <KIND>` | `bare-metal` | Node OS/environment class for manual enrollments: `aws-ec2`, `bare-metal`, `macos`, `container` |

### `kleya node revoke`

```text
kleya node revoke <HANDLE> [--spaces] [--json]
```

Stops this host trusting a Node, then tells the Node. It works when the Node is offline. It can also end the Node's access to your Spaces.

| Flag | Description |
|---|---|
| `--spaces` | Also end the Node's access to every Space configured on this host in which it has access, and change the keys of those Spaces, without asking. Edits that the Node has not stored are not accepted any more |
| `--json` | Print one JSON document at the end. Nothing is asked, and all messages go to stderr |

1. `kleya` marks every local binding of that machine as revoked.
2. The local `kleyad` stores the revocation, closes every open session with the Node, and refuses it from then on. `kleya` prints `revoked node '<HOST_ID>' (closed <N> sessions)`.
3. `kleyad` tells the Node, for at most 30 seconds. If the Node answers, `kleya` prints `node acknowledged the revocation`. Otherwise it prints the reason. In that case, [tasks](nodes.md#agents-that-go-on-without-you) on the Node may go on.
4. With `--spaces`, or on a terminal without `--json`, `kleya` looks for the Node in each Space configured on this host, as [`kleya space members`](#kleya-space-members) does, for at most a minute each. Without `--spaces` it then names the Node and the Spaces in which it has access and asks once, for at most 60 seconds. After a yes it does for each what [`kleya space revoke`](#kleya-space-revoke) does, for at most five minutes each. Otherwise it only prints that the grants are still valid.

Step 4 never changes the result of the steps before it. A Space that fails does not stop the others. stderr names every Space whose access did not end, with the reason and the command for it. The keys of a Space that does not list the Node are not changed. `--allow-undelivered` is never implied: a Space in which another host could not get the new keys is left as it is.

| Exit code | Meaning | What to do |
|---|---|---|
| `0` | Revoked here, and the Node acknowledged now or earlier. If you agreed to end its access to Spaces, it has ended in every Space that listed the Node | Nothing |
| `1` | As for `0`, but you agreed to end its access to Spaces, and a Space could not be checked, was not revoked, may not have been, or has a step left | Run the `kleya space revoke` command that stderr names |
| `76` | Revoked here, but the Node did not acknowledge. This host no longer trusts it. This code also hides a `1` | Repeat the command when the Node is reachable, if you want it to know |
| `74` | A binding could not be stored, or `kleyad` did not confirm. stderr names the step. Also if the result could not be written. This code also hides a `1` | Repeat the command. If `kleyad` did not confirm, `kleya daemon stop` closes open sessions |
| `2` | The Node was never paired | Nothing |

`--json` emits one `JsonData` for exit codes `0`, `1` and `76` (`host_id`, `node_endpoint`, `closed_sessions`, `node_acknowledged`, `reason`, `spaces`) and nothing otherwise. With `74`, read on stderr what became of each Space. `spaces` is `null` without `--spaces`, or if the configured Spaces cannot be listed. Otherwise it has one entry for each configured Space (`space`, `outcome`, `reason`):

| `outcome` | Meaning |
|---|---|
| `revoked` | The Node's access has ended |
| `steps-left` | Its access has ended, and a step named on stderr is left |
| `not-listed` | The Space does not list the Node, and its keys were not changed. The Node can still hold a grant that has not expired |
| `unchecked` | It is not known whether the Node has access. `reason` says why |
| `not-revoked` | The Node has access, and nothing was changed. `reason` says why |
| `unknown` | It is not known whether its access has ended or will end. `reason` says why |

Ctrl-C during step 3 ends only the wait for the Node and gives exit code `76`. During step 4 it means no to the question and starts nothing new. A change that is being stored is completed, and what was done stays done.

Other commands refuse a revoked handle with exit code `2`. `kleya terminate` and `kleya space revoke --node` still accept it. See [Revoking a Node](nodes.md#revoking-a-node) for pairing again and for the Spaces of the Node.

### `kleya node copy`

```text
kleya node copy <HANDLE> <SOURCE> <DEST> [--force] [--resume]
```

Copies one regular file between your workstation and a Node, verified end-to-end with `BLAKE3` (prints `copied <N> bytes blake3=<HEX>`). Prefix the remote path with `:` (exactly one of `SOURCE` or `DEST` must have `:`). Compressed with zstd unless `KLEYA_NO_COMPRESSION=1`.

| Flag | Default | Description |
|---|---|---|
| `--force` | Off | Overwrite an existing destination file (without `--force`, exits `2`) |
| `--resume` | Off | Downloads only: resume an interrupted transfer using `DEST.kleya-part` with remote prefix BLAKE3 verification |

### `kleya node update`

```text
kleya node update <HANDLE> [--core-binary <FILE>] [--binary <FILE>]
```

Brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of this `kleya`. It works whatever revision the Node runs and needs no `KLEYA_ALLOW_REVISION_MISMATCH`.

| Flag | Default | Description |
|---|---|---|
| `--core-binary <FILE>` | `bin_dir/kleyad` | `kleyad` built for the Node. Needed only when the Node's revision differs |
| `--binary <FILE>` | `bin_dir/kleya-noded` | `kleya-noded` built for the Node |

1. Every file that will be pushed is checked first: 1 byte to 256 MiB, in the executable format of the Node's operating system (`ELF` or `Mach-O`). One from `bin_dir` must also pass the [trust checks](troubleshooting.md#trusted-bin_dir-and-plugin-permission-errors). A missing, untrusted or unsuitable file exits `2` before anything is pushed.
2. If the Node's `kleyad` has another revision, the new one is pushed over the authenticated `kleya/core/1` session. The Node checks its `BLAKE3` digest and the revision it reports, swaps it in and restarts into it.
3. `kleya` waits up to four minutes for the Node to return on the new revision. Its return confirms the new `kleyad`. Unconfirmed, the Node restores the previous one after two and a half minutes.
4. `kleya-noded` is pushed and its unit restarted. If it does not register within 15 seconds, or cannot be restarted, the Node puts the previous one back and restarts the unit with it.

```text
updated kleyad on box-1 from 1a2b3c4d5e6f to 6f5e4d3c2b1a
updated kleya-noded on box-1
```

If the revisions already match, the first line reads `kleyad on box-1 already runs 6f5e4d3c2b1a`. Exit `74` means that the Node refused or rolled back a binary, or did not return on the new revision. `kleya-noded` is pushed only after `kleyad` has returned. If the message says that `kleya-noded.service` is not running, [start it on the Node](troubleshooting.md#revision-mismatch-between-kleya-and-kleya-noded-exit-74). Interrupting the wait exits `10`. Running the command again is safe in each case. Restarting `kleyad` ends open sessions on the Node, and mounted Spaces keep running.

---

## `kleya task`

Programs that were [started with `--detach`](nodes.md#agents-that-go-on-without-you). These commands also work on a Node that is not ready. A task that the Node does not have exits `3`.

### `kleya task list`

```text
kleya task list [<HANDLE>...] [--json]
```

Shows the tasks of the Nodes named, or of all paired ones. The columns, separated by tabs, are Node, ID, state, start, last output, workspace (`-` if there is none) and program. The states are `running`, `ended` with the exit status, `lost` (the Node restarted, or the supervisor of the task was killed) and `unknown` (another version of Kleya started it).

`--json` has one item for each Node: `node`, `host_id`, and either `tasks` or `error`. If a Node does not answer within 15 seconds, the others are shown, stderr names it, and the exit code is `74`.

### `kleya task log`

```text
kleya task log <HANDLE> <ID> [--follow]
```

Writes what the Node has kept of stdout and stderr to the same streams, unchanged. stderr says how much is missing. `--follow` goes on until the task ends, and then says how. The exit code is `0` whatever the status of the task is, and `74` if the connection is lost. Ctrl-C ends the command and not the task.

### `kleya task stop`

```text
kleya task stop <HANDLE> <ID>
```

Ends a task with everything that it started: `SIGTERM`, and `SIGKILL` 10 seconds later. Exits `0` also if it had ended before.

### `kleya task remove`

```text
kleya task remove <HANDLE> <ID>
```

Deletes the output and the record of a task that has ended or is lost. Exits `2` if it still runs.

---

## `kleya space`

Manage encrypted Spaces, workspaces, scratch, artifacts, credentials, commit signing, and local `kleya-spaced` daemons. Local Space commands require zero compute provider plugins.

### `kleya space init`

```text
kleya space init <NAME> --bucket <BUCKET> [--prefix <PREFIX>] [--endpoint-url <URL>]
                 [--region <REGION>] [--key-store <STORE>] [--key-selector <SELECTOR>]
                 [--vcs <MODE>] [--cache-max-gib <GIB>] [--no-commit-signing]
                 [--author-name <NAME> --author-email <EMAIL>]
```

Needs `kleya-spaced` on this host (`kleya cap enable spaces`), and exits `2` without it.

Exits `2` and changes nothing if this host already has a configuration, a root key or an access record of `<NAME>`. No option replaces a Space: see [`this host already has a Space`](troubleshooting.md#this-host-already-has-a-space-exit-2).

Exits `2` and changes nothing if the prefix holds a Space or parts of one, and `74` if it cannot be listed: see [the prefix is in use](troubleshooting.md#the-prefix-of-a-new-space-is-in-use-or-unknown-exit-2-or-74). Exit `0` means that the Space is stored in the bucket.

If the upload fails (`74`) or you press Ctrl-C (`130`), the configuration and the root key stay, and the same command finishes the Space with the same key. Options that you give again must agree with `<NAME>.json`, except `--vcs`, which applies as given. See [`init` did not finish](troubleshooting.md#init-did-not-finish-exit-74-or-2).

| Flag | Default | Description |
|---|---|---|
| `--bucket <BUCKET>` | Required | S3-compatible bucket name |
| `--prefix <PREFIX>` | `""` | Optional key prefix within the bucket. Nothing of another Space may be there |
| `--endpoint-url <URL>` | Unset | Custom S3-compatible endpoint URL (R2, Tigris, MinIO) |
| `--region <REGION>` | Unset | S3 region name |
| `--key-store <STORE>` | `file` | Where the root key goes: `file` or `macos-keychain`. 1Password needs [a step by hand](spaces.md#initialize-kleya-space-init): `op` and `windows-credential-manager` exit `2` here |
| `--key-selector <SELECTOR>` | Unset | For `op`, which `init` refuses. Set `key_selector` in `<NAME>.json` instead |
| `--vcs <MODE>` | `both` | Enabled VCS mode: `git`, `jj`, or `both` |
| `--cache-max-gib <GIB>` | `20` | How much file content this machine keeps, in GiB, from 1 to 16,384 |
| `--no-commit-signing` | Off (signing enabled) | Do not [sign commits](spaces.md#unattended-hybrid-commit-signing--verify-commit) |
| `--author-name <NAME>` | `user.name` of your global Git settings | Commit author name (must be paired with `--author-email`). `{workspace}` becomes the name of the workspace |
| `--author-email <EMAIL>` | `user.email` of your global Git settings | Commit author email (must be paired with `--author-name`). `{workspace}` becomes the name of the workspace |

The last line on stdout is `commits are made as 'Name <email>'`, or starts with `no author` if Git has no name or no email for you, or one that commits in a Space cannot have. See [Author of commits](spaces.md#author-of-commits).

### `kleya space mount`

```text
kleya space mount <NAME> [--mountpoint <DIR>] [--ws <WS>] [--lease-mode strict|optimistic]
                  [--site <LABEL>]
```

Opens the Space as a folder on this machine, for 24 hours. It starts `kleya-spaced`, and needs the root key and access to the bucket. Only the user who runs the command can use the mount; other users and root are refused. Run it again to resume a Space whose grant has [expired](spaces.md#when-the-grant-expires).

The local store is where [`store_dir`](spaces.md#put-the-local-store-on-another-disk) in the configuration says. If a store exists elsewhere, or its disk is not there, the command exits `2` before it asks for a key, and changes nothing. If the Space is mounted already and the command only renews its grant, a store that is elsewhere is a warning. When it makes a new store, it says on stderr where. If edits of this host are in [quarantine](#kleya-space-quarantine) and not restored, it names them on stderr with the commands that bring them back.

Exits with status 2 and signs no grant on a machine that [can never mount a Space](troubleshooting.md#this-machine-cannot-mount-a-space).

Ctrl-C while `kleya-spaced` attaches the Space exits `130`. It still completes the mount; `kleya space status` shows the result.

| Flag | Default | Description |
|---|---|---|
| `--mountpoint <DIR>` | `~/space/<NAME>` | Local mountpoint directory. Exits `2` if it has files in it, or if the Space is mounted elsewhere |
| `--ws <WS>` | Unset | Workspace to attach at once. It does not limit this machine to that workspace |
| `--lease-mode <MODE>` | `optimistic` | [Offline lease mode](spaces.md#lease-heartbeats-and-offline-modes) of `--ws`: `optimistic` stays writable offline, `strict` is read-only after 120 seconds without S3 |
| `--site <LABEL>` | `hydration.local_site` | Site of this machine for [rules about sources](spaces.md#choosing-sources-yourself) |

### `kleya space unmount`

```text
kleya space unmount <NAME> [--force] [--offline] [--discard [--yes]]
```

| Flag | Default | Description |
|---|---|---|
| `--force` | Off | Unmount even if the mountpoint is busy or a flush fails |
| `--offline` | Off | Skip the flush and the lease release |
| `--discard` | Off | Delete the local store too, with edits that are stored nowhere else. Says what would be lost and asks; `10` if you decline or there is no terminal. Works without a running daemon; `3` if there is nothing to delete. If the disk with the store is not there, gives the store up instead |
| `--yes` | Off | Do not ask. Only with `--discard` |

Edits that are not stored in the bucket are [kept on the host](spaces.md#what-stays-on-a-host) unless you give `--discard`. The command then says on stderr what is kept, and exits `0`. Without `--force` or `--offline` it refuses with `2` if the grant has expired and there may be such edits. A busy mountpoint exits `74` and changes nothing. So do, once, files that [lack something that programs have written](troubleshooting.md#lack-something-that-programs-have-written-exit-74). With `--force`, `--offline` or `--discard` the command goes on and names them on stderr. Ctrl-C ends only the wait, with `130`: `kleya-spaced` goes on to unmount the Space. See [Unmounting](spaces.md#garbage-collection-unmounting-and-daemon-lifecycle).

### `kleya space status`

```text
kleya space status <NAME> [--json]
```

Shows Space name, `space_id`, mount state, mountpoint, online peer count, leased workspaces, what the grant of this host allows (`grant=shared-write` or the names of workspaces) and when it ends, and [what is stored on this host only](spaces.md#what-stays-on-a-host). It needs no running daemon if a local store is kept. In `--json`, `copy` is `null` on a host that mounts the Space. A line of its own says if the Space [has no manifest](troubleshooting.md#there-is-nothing-of-the-space-or-the-space-has-no-manifest).

`store_dir=` is the directory that has the local store. If the [configuration](spaces.md#put-the-local-store-on-another-disk) names another one, `configured_store_dir=` shows it. `--json` always has both as `store_dir` and `configured_store_dir`. If the directory is not there, the command exits `2`. If the Space is not mounted and nothing of it is kept on this host, it exits `74` and [names the command that mounts it](troubleshooting.md#space-name-is-not-mounted-on-this-host-exit-74).

A line on stderr names files that [may lack something that programs have written](troubleshooting.md#lack-something-that-programs-have-written-exit-74). `--json` always has them in `refused_writes`, each with `path`, `workspace`, `reason` (`read-only`, `no-space`, `too-large` or `failed`), `count`, `first_at` and `last_at`. There are at most 64, and `refused_writes_left_out` is the number of the others.

A line on stderr names each workspace that [has a repository of its own](troubleshooting.md#a-workspace-has-a-repository-of-its-own), whose commits no other host sees. `--json` has `checkouts` in place of that: the branch to begin at (`branch`) and the `workspaces` that are `empty` or have an `own-repository`. It is `null` if the Space is not mounted or `kleya-spaced` is older.

One line for each workspace has its `state`, `unflushed_files`, `unflushed_bytes`, `last_flush` and `last_error`:

| State | Meaning |
|---|---|
| `clean` | Every edit is in the bucket |
| `pending` | Edits wait for the next flush |
| `flushing` | Edits are being uploaded |
| `failing` | Edits wait, and the last flush failed or the lease in the bucket was refused. A flush is repeated by itself. If another host has taken the workspace, you cannot change it any more. Also shown if [the disk of the local store has failed](troubleshooting.md#every-write-to-a-space-fails-with-inputoutput-error) |
| `paused` | A `strict` workspace could not check its lease for 120 seconds. It is read-only until it can, and keeps its edits |
| `fenced` | Another host has taken the workspace. Edits that were not stored are in [quarantine](#kleya-space-quarantine) |
| `suspended` | Edits wait for a new grant. Mount the Space again |

A `pending` workspace with no unflushed files has only deletions, renames or changed modes. `unpublished=` lists the directories with data that only this host can show: `repo/`, `artifacts/`, `shared/` or `ws/.quarantine/`. `store=retained` means that the Space is not attached and its local store is kept, and `unflushed_edits=possible` that this may have edits that are stored nowhere else or are in quarantine.

If there is something to say about `repo/`, `artifacts/` and `shared/`, a line starting with `shared` follows:

| Field | Meaning |
|---|---|
| `state` | `clean`, `pending`, `publishing` or `failing`: whether [shared data](spaces.md#branches-that-all-hosts-share) waits to be stored, or on a host limited to workspaces its [commits and artifacts](spaces.md#commits-of-other-hosts). `incomplete`: nothing waits, but [commits of other hosts are missing](troubleshooting.md#commits-of--are-missing-here-and-in-the-shared-data) |
| `last_published`, `last_applied` | When this host last stored its own, and last had everything of the others, both their shared data and their contributions |
| `diverged_refs`, `conflict_paths` | Copies of branches and files that this host and another one had changed differently. A copy of a branch disappears once you have merged it. Delete the others when you no longer need them |
| `local_only` | What stays on this host, such as `refs/stash`, `config remote.origin.url` or `artifacts/report.txt`, if that file was not renamed into place |
| `last_error` | Why something is not stored, or shared data or a contribution of another host not shown. `jj may hide commits in ws/<ws>: …` says that a [setting of `jj`](spaces.md#using-jj-in-a-space) could not be made |

If the daemon runs, a line for each connected host and for S3 shows how file contents are read from it: `source`, `site`, `strategy`, `inflight`, `hits`, `misses`, `failures`, `hedge_wins`, and `p50_ms` and `p95_ms` once 8 recent requests have been measured. The last line has the `site` of this host, `policy_blocked_reads`, and the use, limit, evictions and uncached chunks of the chunk cache.

`--json` emits `JsonData`: `space_name`, `space_id`, `daemon_running`, `mounted`, `mountpoint`, `leased_workspaces`, `online_peers`, `store_retained`, `store_flushed` (`null` if no store is kept), `durability` (`workspaces`, `unpublished_areas` and `shared`, or `null` if they cannot be read without the key), `hydration` (`site`, `sources`, `policy_blocked_reads` and `cache`, or `null` if the daemon does not run or has had no grant), `grant` (`role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` if the Space has no live grant), `stuck_mount` (what [a mount that was removed by force](troubleshooting.md#programs-or-sync-hang-after-a-space-was-unmounted-by-force) can still make wait, or `null`), and `lost_writes` (that [something was not saved](spaces.md#when-the-grant-expires) when the grant ended, or `null`). `manifest_missing` is `true` if the Space was attached without `manifest.sealed` and so has the default settings, `false` if it was not or is not attached now, and `null` if no daemon runs; see [there is nothing of the Space, or it has no manifest](troubleshooting.md#there-is-nothing-of-the-space-or-the-space-has-no-manifest). `quarantines` has the quarantines of this host that are not restored: up to 16 `names` and the `count` of all, or `null` if that is not known.

### `kleya space store move`

```text
kleya space store move <NAME> [--json]
```

Moves the [local store](spaces.md#put-the-local-store-on-another-disk) of the Space on this host to where `store_dir` in the configuration says, with every edit in it. The Space must not be mounted. The old store is deleted only after the new one was compared with it and is in use. Without a store, the command records the place for the next mount.

The place goes to stdout, and progress to stderr. `--json` prints `space_name`, `store_dir`, `copied_bytes` and `leftover`, which is the path of an old store that could not be deleted, or `null`.

| Exit | Meaning |
|---|---|
| `0` | The store is where the configuration says |
| `2` | The Space is mounted, the place of the store is not there, there are two stores, an earlier version of Kleya still uses one of the places, or the new place is not suitable. The old store counts |
| `3` | This host does not know the Space |
| `74` | Copying or comparing failed, there is too little room, or another move is under way. The old store counts, unless the message says that both were kept. Repeat the command |
| `130` | Interrupted. The old store counts, and the copy is deleted. If `kleya-spaced` does not answer, the command says so after 2 seconds, and the store may still be moved |

### `kleya space ws`

```text
kleya space ws attach <NAME> <WS> [--lease-mode strict|optimistic] [--takeover]
                      [--from <REVISION>]
kleya space ws flush <NAME> <WS>
kleya space ws release <NAME> <WS>
kleya space ws list <NAME> [--json]
```

- `attach`: creates or leases `<WS>` (`--lease-mode` defaults to the mode with which the Space was last mounted or attached on this host, or else `strict`). `--takeover` takes the workspace from another host, for example one that is gone.
- `attach --from <REVISION>`: also checks out a branch, tag or commit in the workspace, which must be empty. In a Space made for `jj`, as by default, the workspace is then [ready for `jj`](spaces.md#begin-with-jj), and needs `jj` 0.48.0 or newer. With `--vcs git`, it is on a new branch with the name of the workspace. Exits `2` if there is no such revision, the workspace has files, or the Space is not mounted here, and `74` if `git` or `jj` fails. If it fails or you interrupt it (`130`), what it has made is removed and the workspace stays attached. It never removes or replaces a file of yours.
- `attach` without `--from` says on stderr if the workspace is empty, with the command that fills it. So do `kleya space mount --ws`, `kleya space attach`, `kleya launch --space` and `kleya node harness --space`.
- `flush`: waits until every edit made so far is in the bucket. Edits are also [stored in the background](spaces.md#when-edits-are-stored), so this is only needed to be certain. If you interrupt it, it exits `130` and the flush goes on. Exits `74` if the edits cannot be stored, and `75` if another host has taken the workspace. Also exits `74`, once, if files of the workspace [lack something that programs have written](troubleshooting.md#lack-something-that-programs-have-written-exit-74). Everything else is stored then.
- Ctrl-C while `attach` or `release` waits for `kleya-spaced` exits `130`. The daemon goes on, and `kleya space status` shows the result.
- `release`: makes the workspace read-only, flushes its edits and releases the S3 lease. If it fails, the workspace is writable again and still held. Commits made here go with it, and the release fails if they cannot be stored. Like `flush`, it fails once for files that lack something, and then releases nothing. Names what a host that attaches the workspace does not get, such as a stash.
- `list --json`: emits `JsonList` of `{"workspace": "<ws>"}`.

### `kleya space attach`

```text
kleya space attach <NAME> --node <NODE> (--ws <WS>... | --shared-write [--ws <WS>])
                   [--mountpoint <PATH> | --no-mount] [--lease-mode strict|optimistic]
                   [--grant-ttl-hours <HOURS>] [--site <LABEL>]
```

Gives a paired Node access to the Space for a limited time, and opens it there. The machine on which you run it needs the root key, `kleya-spaced` and access to the bucket. The Node never gets the root key.

The new grant replaces the one that the Node has, with the options you give this time. stderr says what the Node loses by that. The last grant is [not revoked](spaces.md#what-a-node-may-change). Without `--ws` and `--shared-write` the command exits `2`, signs nothing and names the workspaces that the Node says it holds.

| Flag | Default | Description |
|---|---|---|
| `--node <NODE>` | Required | Paired Node name or host ID |
| `--ws <WS>` | Required without `--shared-write` | Workspace that the Node may change. Repeat it for each one, up to 64. The first one is attached; with `--shared-write`, give at most one |
| `--shared-write` | Off | Do not limit the Node to workspaces that you name, but let it change [the whole Space](spaces.md#what-a-node-may-change), including the branches, artifacts and `shared/` of all hosts |
| `--mountpoint <PATH>` | Where it was mounted there before, or `~/space/<NAME>` | Absolute path on the Node at which to mount the Space. Exits `2` if the directory has files in it, or if the Space is mounted elsewhere |
| `--no-mount` | Off | Attach the Space without mounting it. Exits `2` if it is mounted |
| `--lease-mode <MODE>` | `strict` | [Offline lease mode](spaces.md#lease-heartbeats-and-offline-modes): `strict` or `optimistic` |
| `--grant-ttl-hours <HOURS>` | `24` (1 to 720) | How long the Node has access, in hours |
| `--site <LABEL>` | Unset | Site of the Node for [rules about sources](spaces.md#choosing-sources-yourself). Without it the Node has none, whatever it had before |

### `kleya space scratch`

```text
kleya space scratch path <NAME>
kleya space scratch clean <NAME> [--host-files]
```

Without `--host-files`, these print or empty `<mountpoint>/scratch`. Kleya puts nothing there, so you do not need them.

`--host-files` deletes what tools of the Space keep outside the mount on this host, in `~/.cache/kleya/workspaces/`, and nothing in the mount. It also works while the Space is not mounted, for example after a crash. It waits until everything is deleted, which can take minutes. Ctrl-C ends the command with status `130`, and a daemon that serves the Space goes on with the deletion. It exits `74` if something could not be deleted, and names the directory.

### `kleya space quarantine`

```text
kleya space quarantine list <NAME> [--json]
kleya space quarantine restore <NAME> <QUARANTINE> [--host <HOST>] [--ws <WS>] [--dry-run] [--json]
kleya space quarantine delete <NAME> <QUARANTINE> [--host <HOST>] [--yes] [--discard-commits]
```

Works on edits that a host made to a workspace which another one had taken over. See [quarantine recovery](spaces.md#getting-edits-back-from-a-quarantine). `<QUARANTINE>` is `<ws>@epoch-<N>`, as `list` prints it. The Space has to be mounted or attached on this host.

`list` prints the quarantines of all hosts, one row each, with tabs between the columns: name, host (`this-host`, or the first 8 characters of its ID), time, `files=`, `edited=`, `bytes=`, place and content.

| Place | Meaning |
|---|---|
| `here+bucket` | The tree is in `ws/.quarantine/` on this host, and the bucket has it too |
| `bucket` | It is of another host, or this host has lost its local store |
| `here` | The bucket has no record of it. `restore` cannot be used. Copy the files, or finish an interrupted `delete` |

| Content | Meaning |
|---|---|
| `complete` | Every file can be read |
| `edits` | Every edited file can be read. A file that was not edited is gone |
| `incomplete` | An edited file is gone, or it is not known which files were edited |
| `unknown` | This could not be found out. stderr says why |

`restore` brings the edited files back to a workspace that this host holds. `--ws` names another one than that of the quarantine. It prints an outcome, the path and, for `beside`, the name of the copy for each file, and then a summary:

| Outcome | Meaning |
|---|---|
| `written` | The file is at its path |
| `beside` | The workspace has a newer version, which stays. The restored file is beside it as `<file>.conflict-<host>` |
| `kept` | The file was deleted in the quarantine. It stays in the workspace |
| `missing` | The content of the file is gone |

- `--dry-run` prints the same and changes no file.
- The host that made the edits reads them from its disk, another one from the bucket. If that takes longer than a second, progress is on stderr: how much is to be copied, `copied 100 of 300 MiB` every five seconds, and when the workspace is being stored.
- Exits `74`, after printing the result, if a file is `missing`, if the restored files are not stored in the bucket yet, or if not all commits and artifacts are shown. Keep the quarantine until `kleya space ws flush` succeeds, or until another `restore` shows the commits.
- Exits `74` once, and restores nothing, if files of the workspace [lack something that programs have written](troubleshooting.md#lack-something-that-programs-have-written-exit-74).
- Exits `3` if this host does not hold the workspace. Attach it first with `kleya space ws attach`.

`delete` deletes one quarantine on this host and in the bucket, and asks first. Without `--yes` and a terminal it exits `10`. With `--yes`, it exits `2` and deletes nothing if the quarantine has commits, branches, tags or artifacts that this host has nowhere else, or if that cannot be told. Merge the branches and copy the artifacts that `restore` shows, make the tags that the message names, or add `--discard-commits`. That of another host needs `--host` and a grant for the whole Space.

`--host` takes the ID of a host or its first 8 or more characters. `list --json` prints whole IDs. Ctrl-C ends the wait with status `130`, but the daemon can still finish.

`list --json` emits `JsonList` with `quarantine`, `workspace`, `epoch`, `host`, `this_host`, `local`, `stored` (`snapshot`, `winning_epoch` and `created_at`, or `null` without a record), `files`, `bytes`, `edited`, `has_commits`, `content` and `problem`. `restore --json` emits `JsonData` with the number of each outcome and of `unchanged` files, `files` (`path`, `outcome`, `copy`), `knows_base`, `snapshot`, `not_stored` and `commits`.

### `kleya space artifact`

```text
kleya space artifact publish <NAME> <FILE> [--key <KEY>]
kleya space artifact list <NAME> [--json]
kleya space artifact get <NAME> <KEY> <DEST>
```

- `publish` copies `<FILE>` to `<mountpoint>/artifacts/<KEY>`, where it appears once it is complete. `--key` defaults to the basename of `<FILE>` and can contain directories. An existing artifact is replaced as a whole, and programs that are reading it can finish. `publish` exits `74` if `<FILE>` changes while it is copied. A key that names a directory, begins with `.ws/` or leads out of `artifacts/` is refused with status `2`.
- `list` prints the keys of all [published](spaces.md#artifacts-and-shared) files, including those in directories. Artifacts of other hosts are below `.ws/<ws>/`. `--json` emits `JsonList` of `{"key": "..."}`. Files that were written directly to their path are not published, and are mentioned on stderr only. Files `._<name>` in which macOS keeps [extended attributes](spaces.md#extended-attributes-on-macos) are left out.
- `get` copies an artifact to the file `<DEST>`, which it replaces as a whole. A pipe or device is written directly.

Ctrl-C and `SIGTERM` end `publish` and `get` with status `130` and leave everything as it was, apart from what a pipe or device has received. If `kleya-spaced` does not answer, the command says after 20 seconds that a hidden file can be left. A later `publish` removes one in `artifacts/`. On Linux, the process can then stay until the kernel gives up what it still wants to store. If you no longer need the unflushed data, repeat `sudo umount -f MOUNTPOINT` until the process has ended.

### `kleya space creds`

```text
kleya space creds sync <NAME> --preset <NAME[=VARIABLE]>... [--ttl-hours <HOURS>] [--persist-s3] [--node <NODE>]
kleya space creds revoke <NAME> [--node <NODE>]
```

- `sync`: gives credentials to all programs in the Space on this machine, or on `--node <NODE>`. It asks first and needs a terminal, unless every one is a stored secret that goes to a Node and is [approved in advance](credentials.md#approving-secrets-in-advance). Otherwise it exits `10`. All are sent or none.
  - `--preset`: `aws`, `github`, `agent`, `gcp`, `azure`, `cloudflare`, `git`, or the name of a [stored secret](credentials.md#stored-secrets). Repeat it for several. `NAME=VARIABLE` gives the value another variable, such as `npm=NODE_AUTH_TOKEN`; not for `aws`, `azure` and `git`.
  - `--ttl-hours` (1 to 168): wipes the copy earlier than the source ends. For a stored secret it sets the life of the copy, which is 24 hours without it.
  - `--persist-s3`: also stores them encrypted in the bucket, where every member of the Space can read them. A stored secret is refused with it.
  - Ctrl-C ends it with `10`, wherever it waits. If it was already sending, stderr says that the receiver can have got the credentials, and how to wipe them there.
- `revoke`: removes the credentials from memory, on this machine or on `--node <NODE>`. The host stays a member of the Space; [`kleya space revoke`](#kleya-space-revoke) ends that.

### `kleya space verify-commit`

```text
kleya space verify-commit <NAME> <REV> [--json]
```

Checks who signed a commit of Git or `jj`. The Space need not be mounted. `--json` emits `JsonData` (`verified`, `cert_id`, `author`, `reason`).

| Exit | Meaning |
|---|---|
| `0` | Verified: the commit was signed in this Space, under a grant that counted. `reason` is `null` |
| `1` | Not verified. stdout has `verified=false reason=<why>`: the commit is not signed, was not signed in this Space, or its signature does not count, for example because its attestation reached the bucket too late. `cert_id` and `author` are `null` |
| `2` | It could not be checked: `<REV>` or the settings of the Space are not valid, or this machine has no access any more |
| `3` | There is no such commit in the repository of the mounted Space, or, if it is not mounted, in that of the current directory |
| `74` | It could not be checked, for example because the bucket does not answer or does not exist |

### `kleya space sign-commit`

```text
kleya space sign-commit -Y <OP> [-f <FILE>] [-n <NAMESPACE>] [-s <SIGFILE>]
                        [-I <PRINCIPAL>] [-U] [-O <OPTION>]... [-r <FILE>]
                        [--space <SPACE>] [--ws <WS>] [FILES]...
```

Signs commits and checks signatures for Git, which calls it like `ssh-keygen -Y`. You do not need to run it yourself. `kleya space exec` sets `gpg.ssh.program` to its own `kleya`, and `kleya -Y <OP> ...` means `kleya space sign-commit -Y <OP> ...`. An option that is not listed here is refused, so that a signature is never checked less strictly than Git asked for.

| Flag | Env | Default | Description |
|---|---|---|---|
| `-Y <OP>` | — | Required | `sign`, `verify`, `check-novalidate`, or `find-principals` |
| `-f <FILE>` | — | Unset | Key marker or `allowed_signers` file path |
| `-n <NAMESPACE>` | — | `git` | OpenSSH signature namespace |
| `-s <SIGFILE>` | — | Unset | Signature file path (for verification operations) |
| `-I <PRINCIPAL>` | — | Unset | Signer principal identity (for `verify`) |
| `-U` | — | Off | The key is in an agent. Git sets it, and it has no effect. Only for `sign` |
| `-O <OPTION>` | — | None | Option for `ssh-keygen`, such as `verify-time=<TIME>`. Repeatable. Not for `sign` |
| `-r <FILE>` | — | Unset | File with revoked keys, for `ssh-keygen`. Not for `sign` |
| `--space <SPACE>` | `KLEYA_SPACE` | Unset | Target Space handle (required for `-Y sign`) |
| `--ws <WS>` | `KLEYA_SPACE_WS` | Unset | Target workspace handle (required for `-Y sign`) |
| `[FILES]...` | — | stdin | Payload file(s) (`-Y sign` writes `<file>.sig`, or prints PEM to stdout when reading stdin; max 1 MiB) |

### `kleya space exec`

```text
kleya space exec <NAME> --ws <WS> [--no-watch] [--no-host-files] [-- <ARGV>...]
```

Runs `<ARGV>...`, or your login shell without it, [in the workspace](spaces.md#programs-in-a-workspace), with the credentials, the author and the commit signing of the Space, and returns its exit code. If the Space is not mounted on this host, it exits `2` and names the command that mounts it. It ends the program and exits `75` if the workspace is [paused or taken by another host](spaces.md#programs-in-a-workspace-that-was-lost), and does not start it if that is so already. With `--no-watch` a program that has started goes on, and its writes fail. `exec` says on stderr if commits get an [invented author](spaces.md#author-of-commits).

pnpm and uv keep their packages, and Cargo its intermediate build files, [outside the mount](spaces.md#packages-and-build-files-outside-the-mount), unless you or the project have set something else. `--no-host-files` keeps them in the mount. `exec` says on stderr where they are when it creates the directory, and which packages in the mount the next install will delete.

### `kleya space gc`

```text
kleya space gc <NAME> [--dry-run]
```

Scans S3 via `kleya-spaced worker` to report (`--dry-run`) or delete snapshots and `.spack` packlets that nothing references and that the store has held for at least 24 hours, and records of [claims](spaces.md#claiming-tasks-in-sharedclaims) that have ended and are at least 30 days old. It is safe while workspaces are in use. Prints one line:

```text
gc dry_run=false unreferenced_snapshots=3 unreferenced_packlets=5 retained_recent=12 expired_claims=2 deleted=10
```

`retained_recent` counts the snapshots and packlets that are too young to be considered. `expired_claims` counts the claim records. One run is limited to four hours.

If a stored record, snapshot or packlet header cannot be read or accepted, `gc` stops with exit `74`, names the object and says how many it had deleted. `--dry-run` stops for the same reasons. See [Troubleshooting](troubleshooting.md#garbage-collection-stopped).

### `kleya space recover`

```text
kleya space recover <NAME> [--copied | --ws <WS> [--mark <EPOCH:UPDATED_AT:ROOT_SNAPSHOT>] [--accept-loss]
                           | --shared [--mark <SLICE:SEQ:UPDATED_AT:ROOT_SNAPSHOT>]... [--accept-loss]
                           | --lost-record [--dry-run] [--revoked <ENDPOINT_ID>@<TIME>]... [--keep <ENDPOINT_ID>]...]
```

Checks every signed record in the bucket via `kleya-spaced worker` and that the snapshot each one names is stored with all its chunks, and repairs what fails. Needs the root key; the Space need not be mounted. See [Checking and repairing stored records](spaces.md#checking-and-repairing-stored-records).

| Flag | Description |
|---|---|
| *(none)* | Check only. Prints the object key and reason (`time`, `multipart`, `grant`, `invalid`, `rolled-back`, `incomplete` or `revoked`) of each failing record, up to 1,000, and the total |
| `--copied` | Accept the storage times of a bucket whose objects were copied from another one |
| `--ws <WS>` | Publish a new lease for a workspace whose stored lease is missing or refused, or names a snapshot that is incomplete. Restores a complete snapshot, and says so if a newer complete one exists |
| `--shared` | Publish new records for the shared branches, commits, artifacts and files, if the stored ones are missing or refused, or name data that is incomplete. Mount a host that still has the data first: it repairs them by itself. See [Repairing shared data](spaces.md#repairing-shared-data) |
| `--mark <MARK>` | Newest lease known to the host that refused the stored one. Copy it from that host's message. The form is `<epoch>:<updated_at>:<root_snapshot>`: two decimal numbers and 64 lowercase hexadecimal characters. The question also prints one for a newer complete snapshot; answer no and add it as printed to use that snapshot. With `--shared`, `union-cas:` or `coord:` comes first, and the flag can be given once for each. Requires `--ws` or `--shared` |
| `--accept-loss` | Restore the marked or current snapshot, or else the newest that can be read, without the files it has lost. If none can be read, the workspace or the shared data becomes empty. Still asks first. Requires `--ws` or `--shared` |
| `--lost-record` | Replace an access record that the bucket and every machine and host have lost. **Ends the access of every host** until you attach it again. Asks first and has no `--yes`. See [A lost access record](spaces.md#a-lost-access-record) |
| `--dry-run` | Only show what is lost, who wrote each workspace last, and which hosts you have to decide about. Requires `--lost-record` |
| `--revoked <ENDPOINT_ID>@<TIME>` | A host that you had revoked, and when, in Unix seconds or as `2026-12-23T08:00:00Z`. What it stored later does not count. Repeat it for each host, up to 63. Requires `--lost-record` |
| `--keep <ENDPOINT_ID>` | A host that had access whenever it stored something, so that all of it counts. It gets no access by this. Repeat it for each such host that the command asks about. Requires `--lost-record` |

| Exit code | Meaning |
|---|---|
| `0` | Every record passes, the repair was made, or there was nothing to repair |
| `1` | Failing records remain (without a flag, or with `--copied`), or no complete snapshot is left (`--ws`, `--shared`). With `--lost-record`: a record is lost (`--dry-run`), only objects with unknown keys were found, or the new record is in force and stderr names what is left |
| `2` | Invalid arguments, no manifest in the bucket, or neither a mark nor an acceptable lease for the workspace. With `--lost-record`: also a host that you have not decided about, a time that is not before the search, or more than 1,024 unknown keys. For those, delete the objects on the `unopened` lines and repeat the command |
| `10` | A repair was declined, or there is no terminal to ask on |
| `74` | The store failed, or the bucket changed while the question was open. With `--lost-record`: also if it is not known whether the new record is in force, which the message says. Run the command again |
| `130` | Interrupted before anything was changed. With `--lost-record`: Ctrl-C while the new record is being stored does not stop that; the command then exits `1`, or `74` if the result is not known |

The check reads two small ranges of every packlet and no file content: about 262,000 requests for 1 TiB. `--ws` and `--shared` do this up to three times. The next `kleya space gc` may delete the snapshot that a repair replaced.

### `kleya space members`

```text
kleya space members <NAME> [--json]
```

Lists the hosts that have access to a Space: endpoint ID, Node name if this machine has paired the host, role, workspaces that it may change (`shared-write` for the whole Space), expiry of the grant, and whether the host has the current keys. Needs the root key; the Space need not be mounted. At most 256 hosts are listed, then the total. `--json` emits `JsonList`.

```text
member=3f9c0a…e1 node=dev role=writer workspaces=agent-1 expires=2026-12-23T14:02:11Z current_keys=true
members=1 listed=1
```

| Exit code | Meaning |
|---|---|
| `0` | Every record that may belong to a member could be read |
| `1` | At least one could not. stderr names its object key and the reason |
| `2` | Access records are in conflict, or this machine's copy of the access record cannot be used |
| `74` | The store failed |

### `kleya space revoke`

```text
kleya space revoke <NAME> (--node <NODE> | --member <ENDPOINT_ID>) [--allow-undelivered] [--yes]
```

Ends a host's access to a Space before its grant expires, and gives the Space new keys. Needs the root key. The host need not be reachable. It releases the workspaces that the host held. It does not remove the host's credentials for the bucket. See [Removing a member](spaces.md#removing-a-member).

| Flag | Description |
|---|---|
| `--node <NODE>` | Node name or host ID, also of a Node that was revoked with `kleya node revoke` |
| `--member <ENDPOINT_ID>` | Endpoint ID, as `kleya space members` shows it. It need not be listed there |
| `--allow-undelivered` | Go on although some hosts with access cannot get the new keys. They fail their writes until you attach the Space there again, and the command exits `1` |
| `--yes` | Do not ask. Without a terminal the command needs this |

Without `--allow-undelivered`, the command changes nothing if a host with access could not get the new keys, and names each with a reason:

| Reason | Meaning |
|---|---|
| `unreadable` | A record of the host is damaged or was refused |
| `unknown-key` | A record was stored under keys that no known access record has, so one is missing |
| `no-presence` | The host holds a workspace but has published no record of itself |
| `over-limit` | More than 256 hosts have access |
| `not-in-record` | The host attached while the change was made |

[Troubleshooting](troubleshooting.md#a-host-cannot-get-the-new-keys) says what to do for each.

| Exit code | Meaning |
|---|---|
| `0` | The change is in force and nothing is left to do |
| `1` | The change is in force, and stderr names what is left: a workspace that was not released or needs repair, a host without keys, a host that does not follow the change, a local copy that could not be saved, or steps that were interrupted. Run the command again |
| `2` | Nothing was changed: unknown Space or Node, invalid endpoint ID, no root key, a host that could not get keys, a local copy that cannot be used, too many held records, or all 256 key generations of the Space used. In the last case, copy your files to a new Space |
| `10` | Declined, or there is no terminal and no `--yes` |
| `74` | The store failed, another machine's changes came first three times, or it is not known whether the change is in force. The message says which. Run the command again |
| `130` | Interrupted before anything was changed. Ctrl-C while the change is being stored does not stop it; the command then exits `1`, or `74` if the result is not known |

### `kleya space rotate-keys`

```text
kleya space rotate-keys <NAME> [--allow-undelivered] [--yes]
```

Gives the Space new keys without ending anyone's access. It also ends a conflict between access records, which makes every other command with the root key exit `2`. Flags and exit codes are those of [`kleya space revoke`](#kleya-space-revoke). Content stored before is not encrypted again. See [Changing the keys](spaces.md#changing-the-keys).

### `kleya space daemon`

```text
kleya space daemon status <NAME>
kleya space daemon stop <NAME> [--force]
```

Inspects the per-Space local `kleya-spaced` process like `kleya space status`, or stops it like `kleya space unmount`.

---

## `kleya creds`

Keeps [secrets](credentials.md#stored-secrets) on this machine for programs on Nodes, can allow in advance that they are sent, and says which Nodes got one. It needs no daemon and no provider plugin. No command prints a value.

```text
kleya creds store <NAME> [--variable <VARIABLE>]
kleya creds remove <NAME>
kleya creds approve <NAME>... [--library <LIBRARY>] [--hours <HOURS>]
kleya creds approve --end [<NAME>...]
kleya creds status [<NAME>] [--json]
```

- `store`: asks for the value on the terminal without showing it, or reads one line from stdin if that is not a terminal. Replaces a secret of the same name. `--variable` is the environment variable that programs get. Only `agent` has a default, `CLAUDE_CODE_OAUTH_TOKEN`. Prints the name, the variable and the fingerprint. Refused on a Node.
- `remove`: deletes the secret from this machine, and succeeds if there is none. Nodes that got it keep it.
- `approve`: asks once, and then lets Kleya send these stored secrets without a question to the Nodes that this machine has launched or launches, for `--hours` (1 to 168, 12 without it). See [Approving secrets in advance](credentials.md#approving-secrets-in-advance). Needs a terminal, and no option answers the question. Prints one line for each secret with the end. With `--library`, the approval is for the MCP servers that this [Library](library.md#approve-servers-in-advance) has now for each secret, and for no program. `--end` ends the approvals of these names, or all of them, and needs no terminal.
- `status`: one line for each stored secret (`secret`, name, variable, fingerprint, `approved until ...` or `not approved`, with the MCP servers if the approval is for some), then one for each delivery to a Node, the newest first (`sent`, time, Node, host ID, name, variable, fingerprint, `asked` or `approved`, and `copy until ...` or `one program`). `--json` emits `JsonData` with `secrets`, `deliveries` and `complete`. `approval` of a secret is `null` or has `expires`, and `servers` if it is for these servers and not for programs. `complete` is `false` if a part of the list of deliveries cannot be read.

| Exit | Meaning |
|---|---|
| `2` | A name, variable or value that is not allowed, more than 64 secrets, `store` or `approve` on a Node, `approve` for a secret that is not stored here or that a plugin or binding supplies, a Library that is not valid or does not use the secret, `--hours` outside 1 to 168, or a file below `~/.config/kleya/creds/` that is not used. `status` prints the rest first |
| `10` | You interrupted the question for the value or the wait for another `kleya creds` command, or the Keychain did not give access. For `approve`: you declined, did not answer within 60 seconds, or there is no terminal |
| `74` | A file or the Keychain cannot be read or written |

A usage error of these commands does not repeat what was typed, because it can be the secret.

## `kleya library`

A [Library](library.md) is one definition of skills, MCP servers and plugins for coding harnesses.

### `kleya library check`

```text
kleya library check <LIBRARY> [--json]
```

Validates a Library and prints its digest, skills, servers with their commands, URLs, header names and credentials, where each harness gets them, and notes about what deserves a look. Contacts no other host and changes nothing. `<LIBRARY>` is a name below `~/.config/kleya/libraries/`, or a path that contains a `/`.

`--json` emits `JsonData`: `name`, `digest`, `size` (bytes), `harnesses`, `skills`, `servers` (each as in `library.toml`, with its `harnesses` written out) and `notes` (`item`, `note`).

An invalid Library exits `2` and names the first rule that it breaks. A file that cannot be read exits `74`.

### `kleya library use`

```text
kleya library use <LIBRARY> [--project[=DIR]] [--harness NAME]... [--follow-links]
                  [--dry-run] [--force] [--json]
kleya library use --none [--project[=DIR]] [--dry-run] [--force] [--json]
```

[Gives a Library to the coding harnesses on this machine](library.md#use-it-on-this-machine), in place of the one in use. `--none` removes it and brings back what was there before. Needs no Node, starts no daemon and ignores `default_library`.

| Option | Effect |
|---|---|
| `--none` | Remove the Library in use. Without one, this is a success |
| `--project[=DIR]` | Only for the [project](library.md#use-it-in-one-project) that `DIR` is in. Default: the current directory. Not with `--follow-links` |
| `--harness <NAME>` | Only for this harness of the Library: `antigravity`, `claude-code`, `codex`, `grok`, `kiro`, `omp` or `opencode`. Repeat it for more. Default: all |
| `--follow-links` | Write through your own symlinks, for example from `~/.codex` into a repository. Needed once for each link |
| `--dry-run` | Print what would change, and change nothing |
| `--force` | Also overwrite or remove what was changed since Kleya wrote it. Never replaces what Kleya did not write |

The rows are those of `attach`, with `this machine` or the root of the project in place of the Node.

| Exit | Meaning |
|---|---|
| `0` | Done, or a `--dry-run` without a conflict |
| `1` | The Library is in use, but a program is missing, or a server was left out because it cannot get its [credential](library.md#credentials-on-this-machine) |
| `2` | The Library is not valid, or something is [in the way](troubleshooting.md#kleya-library-use-is-refused-exit-2). With `--project`, also if the directory cannot be a project or its history cannot be searched. Nothing was changed |
| `10` | A server would get a stored secret, and you did not allow it or there is no terminal to ask at. Nothing was changed |
| `74` | Another command is changing the Library, or a write failed and the earlier state is back |
| `130` | Interrupted. Before the first write nothing was changed, and after it the change was completed |

### `kleya library run`

```text
kleya library run <LIBRARY> [--without-skills] -- <HARNESS> [ARG]...
```

[Starts a coding harness with a Library that only this session has](library.md#use-it-for-one-session), in the current directory. Writes nothing into the project or the settings of the harness. `<HARNESS>` is `claude`, `opencode` (version 1) or `codex`, or a path that ends in one of these names.

| Flag | Description |
|---|---|
| `--without-skills` | Leave the skills of the Library out. `codex` needs it for a Library with skills |

Returns the exit code of the harness, or 128 and the number of the signal that ended it. Before the start:

| Exit | Meaning |
|---|---|
| `2` | The Library or the harness [is refused](troubleshooting.md#kleya-library-run-is-refused-exit-2). Nothing was started |
| `10` | A server would get a [credential](library.md#credentials-on-this-machine), and you did not allow it or there is no terminal to ask at. Nothing was started |
| `74` | Another command is changing a Library, or a file cannot be written |
| `130` | Interrupted |

### `kleya library attach` and `kleya library detach`

```text
kleya library attach <LIBRARY> --node HANDLE... [--dry-run] [--force] [--json]
kleya library detach --node HANDLE... [--dry-run] [--force] [--json]
```

Install, update or remove the Library of paired Nodes, one after another. Repeat `--node` for each. All handles and the Library are checked before the first Node is changed. A failure on one Node does not stop the next.

| Flag | Meaning |
|---|---|
| `--node HANDLE` | Node to change, required and repeatable |
| `--dry-run` | Print what would change, and change nothing |
| `--force` | Also overwrite or remove what was changed on the Node since Kleya wrote it. Never anything that Kleya did not write |
| `--json` | Print `JsonList` |

Each Node gets a row `<node>`, `planned`, `unchanged`, `changed`, `refused` or `failed`, and the name and digest of the Library that it has now, or the reason of a failure. Rows with `create`, `update`, `remove`, `modified`, `missing`, `conflict` (with a reason), `missing-command` and `missing-credential` follow. A warning on stderr names an `mcp.json` that [a run of Kiro can ignore](library.md#kiro).

| Exit | Meaning |
|---|---|
| `0` | Done, or a dry run without a conflict |
| `1` | Attached, but the command or credential of a server is missing on the Node |
| `2` | The Library is not valid, or a Node refused because of a conflict or a changed item. Nothing was changed there |
| `74` | A Node did not answer, or a write failed there. The Node has put the earlier state back, or does so with the next request |
| `130` | Interrupted. No further Node is changed. The Node that was being changed may complete it. `--json` prints the Nodes that were done before, if there are any |

If Nodes end differently, the first of `74`, `2` and `1` is the exit code.

### `kleya library creds`

```text
kleya library creds sync <LIBRARY> --node HANDLE [--ttl-hours HOURS]
kleya library creds revoke --node HANDLE
```

- `sync`: sends the credentials that the MCP servers of an attached Library name to one Node. It lists the servers and asks first. That needs a terminal, unless every credential is a stored secret that is [approved for these servers](library.md#approve-servers-in-advance). All are sent or none. The Node must have the Library as it is on your machine. See [Send credentials to a Node](library.md#send-credentials-to-a-node).
  - `--ttl-hours` (1 to 168): when the Node wipes them. Without it, that is after 24 hours if a stored secret is among them, and otherwise when the first of them ends. A credential that ends earlier ends all of them.
- `revoke`: wipes them on the Node. Programs that run there keep what they got.

| Exit | Meaning |
|---|---|
| `0` | Sent or wiped. Also if the Library needs no credentials, or the Node had none |
| `2` | The Library is not valid, the Node has another one or none, a credential has no source or a value that its place does not allow, or `--ttl-hours` is out of range. Nothing was sent |
| `10` | You declined or interrupted a question, or there is no terminal and no approval for all of it. Nothing was sent |
| `74` | The Node did not answer, or did not take or wipe the credentials |
| `130` | Interrupted while it waited for the Node. If `sync` was already sending, stderr says how to wipe the credentials there |

### `kleya library status`

```text
kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]
```

Shows this machine, the project of the current directory if it has a Library, and every paired Node, or with `--here` only this machine and all its projects, or with `--node` only the named Nodes, as `current`, `outdated`, `drifted`, `unknown`, `none` or `unreachable`, with the rows of `attach` for what is wrong. The row `credentials-until` says when a Node wipes the credentials of its servers. See the [Library Guide](library.md#status). Exits `0` if all are `current` with nothing missing, `74` if one is `unreachable`, and otherwise `1`. A Node without a Library counts only if you name it, and this machine only with `--here`. Without a paired Node, no daemon is started.

`--json` of `use`, `attach`, `detach` and `status` emits items with `place` (`machine`, `project` or `node`), `node` (null except for a Node), `path` (the home directory of this machine or the root of the project, null for a Node), `state` (null for a change that was not made), `report` (null if there is none) and `reason`. `report.loose_files` lists each `mcp.json` that a run of Kiro can ignore, below the home directory or the root of the project, or as an absolute path.

---

## `kleya config`, `kleya completions`, and `kleya update`

### `kleya config`

```text
kleya config show    # prints loaded config + defaults as canonical TOML (before CLI overrides)
kleya config path    # prints loaded config file path or "<defaults; no file loaded>"
```

### `kleya completions`

```text
kleya completions <SHELL>   # bash | zsh | fish | elvish | powershell
```

Prints a shell completion script to stdout.

### `kleya update` (alias: `kleya upgrade`)

```text
kleya update [--check] [-y|--yes] [--pre] [--version <VERSION>] [--json]
```

Moves `kleya` and every other Kleya release binary in `capabilities.bin_dir` (`kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) to one release. Archives are verified against its `blake3.sum` over TLS 1.3 (`X25519MLKEM768` preferred). Third-party binaries, including every `kleya-auth-*`, are left unchanged and named on stderr.

- The target is the release named by `--version`, or else the newest one, unless that is older than the running `kleya`. If there is none, the command says so and exits `0`.
- Each binary is asked for its `--version`. Those that do not report the target version are replaced, even if `kleya` itself is current.
- If the release lacks the archive of a binary to be replaced, the command exits `74`, names it, and replaces nothing. So does an installed binary that fails the [trust checks](troubleshooting.md#trusted-bin_dir-and-plugin-permission-errors). `--check` reports both too.
- Every new binary is downloaded, verified and tried before the first is replaced. `kleya` is replaced last. Interrupted before that, the command replaces nothing and exits `10`.
- If replacing a binary fails part way, the command exits `74` and names what was replaced and what was not. Run it again to complete the update.

| Flag | Default | Description |
|---|---|---|
| `--check` | Off (conflicts with `--yes`) | Print one line per binary with what would be done to it, without downloading an archive or replacing a file |
| `-y`, `--yes` | Off | Skip interactive confirmation (required when stdin is not a terminal) |
| `--pre` | Off (conflicts with `--version`) | Consider prereleases even from a stable build (prerelease builds automatically consider prereleases) |
| `--version <VERSION>` | Latest | Install a specific release version (such as `0.1.0` or `v0.1.0`), including downgrades |
| `--json` | Off | Emit one `JsonData<UpdatePlan>` on stdout (`current_version`, `target_version`, `entries[]` with `binary`, `target`, `archive`, `blake3`, `action`: `replace` \| `stage-only` \| `unchanged`), at once with `--check` and otherwise after the last replacement. `blake3` is `null` for an `unchanged` binary. All messages go to stderr |

---

## Exit codes

A command that runs a program, such as `kleya node exec`, returns the exit code of the program. Otherwise the code says what happened, and stderr has the reason:

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | The command ran, and something needs attention or is not done. stderr or the output names it. For example `kleya status` found a problem, `space verify-commit` found no valid signature, `space recover` found records that fail, `space members` could not read a record, `space revoke`, `space rotate-keys` or `node revoke` have a step left, or a Library is attached or in use and a program or credential is missing. Rarely: the start script of a Node is larger than the 16 KiB that AWS allows |
| `2` | Invalid config, flags, document, destination exists without `--force`, a memory limit that the Node cannot keep, missing/disabled capability or provider, a binary Kleya does not publish named for install or update, `cap update --node` or `node update` without a suitable local binary, a Space grant that has expired or was revoked, a Space whose access records are in conflict, or non-TTY `update` without `--yes` |
| `3` | Target Node, binding, default VPC, or subnet not found |
| `4` | Multiple Nodes matched the handle |
| `6` | Node did not reach `running` within wait timeout (600s default) |
| `8` | The Node is not ready, its bootstrap has failed, or it did not become ready within 15 minutes. The text has the Node's reason |
| `9` | Target Node lacks Kleya management ownership |
| `10` | Confirmation or interactive session consent declined, not given in time or needed without a terminal, `kleya update` interrupted before it replaced anything, or the wait of `kleya node update`, `kleya node enroll`, `kleya cap enable --node`, `kleya space attach`, `kleya space creds` or a request to a provider plugin interrupted. The Node may go on with a change that it has received |
| `70` | Compute provider plugin or auth adapter error |
| `71` | The provider has no capacity for this size, market and place now. Nothing was started; try later, or another size, market or zone |
| `72` | A quota of the provider account is reached. Nothing was started, and repeating does not help |
| `74` | Local I/O, a Node that does not answer, a connection to a Node that [ended before the program did](troubleshooting.md#the-connection-to-node--ended-before-the-program-did-exit-74), output that cannot be written, IPC failure, an invalid reply of a plugin, daemon or Node, unreachable `kleyad.sock`, revision mismatch, also with the [`kleya-spaced` of a Space](troubleshooting.md#kleya-spaced-of-space--is-of-build--exit-74), copy/update verification failure, a release that lacks an installed binary, an update that stopped part way, a pushed binary that the Node refused, rolled back or never confirmed, a `space gc` or workspace flush that cannot confirm that data is safe, or a `status` that found no problem but could not ask everything |
| `75` | Another host has taken the Space workspace, or it is `strict` and paused after 120 seconds without S3. `kleya space exec` has stopped its program |
| `76` | The Node is revoked on this host and its sessions are closed, but it did not acknowledge. Repeat `kleya node revoke` to tell it again |
| `77` | A program on a Node failed after its session [ran out of memory](nodes.md#memory). stderr has the limit that was reached and the status of the program. Repeat it with fewer parallel jobs or on a larger Node |
| `130` | Cancelled via `SIGINT` / Ctrl-C, also while a program ran on the Node, or while `kleya space` waited for `kleya-spaced` or for a key store. `kleya-spaced` completes a mount, an unmount, a flush, or the attach or release of a workspace that it has begun |

`kleya connect`, `kleya node exec`, `kleya node harness`, `kleya node apply`, `kleya library run` and `kleya space exec` return the exit code of the program, unless `space exec` had to stop the program (`75`), or the program of `node exec`, `node harness` or `node apply` failed after its session ran out of memory (`77`).

---

## Companion daemon and helper binaries

`kleya` starts these programs when it needs them, and a launched Node runs them as services. You start them yourself only on [a machine of your own that is to be a Node](nodes.md#bare-metal-macos-and-container-nodes).

Each of them answers the single argument `--version` with its name and version, such as `kleyad 0.1.0`, and exits `0`. `kleya update` relies on it.

### `kleyad` (Core networking & capability bus daemon)

```text
kleyad [-v|--verbose] [--json-logs] serve [--state-dir <DIR>] [--run-dir <DIR>]
       [--bin-dir <DIR>] [--system-node] [--loopback-only]
kleyad [-v|--verbose] [--json-logs] fingerprint [--state-dir <DIR>] [--system-node]
kleyad revision
```

- `serve`: Runs the headless Core daemon owning the host `iroh` endpoint and `kleyad.sock` / `kleyad-streams.sock`. Refuses the runtime directory `/run/kleya` without `--system-node`. Defaults: workstation (`~/.config/kleya/daemon`, 15m idle exit), `--system-node` (`/var/lib/kleya`, `/run/kleya`, `/opt/kleya/bin`, no idle exit). `--loopback-only` binds `iroh` to `127.0.0.1` only, without a relay, for offline testing: no other host can connect, and `kleyad` can connect to none.
- `fingerprint`: Prints the durable 64-hex composite BLAKE3 host fingerprint without creating missing keys.
- `revision`: Prints the build revision string.

### `kleya-noded` (Nodes execution capability daemon)

```text
kleya-noded serve [--config <FILE>] [--state-dir <DIR>] [--run-dir <DIR>]
                  [--kleyad-socket <PATH>] [--home-dir <DIR>]
                  [--readiness cloud-init|immediate] [--system-node]
kleya-noded revision
```

`kleya-noded task` is the supervisor of one [task](nodes.md#agents-that-go-on-without-you). `kleya-noded` starts it, and you never do.

- Connects to `kleyad` and serves `kleya/node/1` sessions. Default `state_dir`: `/var/lib/kleya/nodes`; default `readiness`: `immediate` (overridden to `cloud-init` by `/etc/kleya/noded.json` on AWS EC2 Nodes); default `home_dir`: `$HOME` (fallback `/home/ec2-user`).

### `kleya-spaced` (Spaces NFSv3 & S3 capability daemon)

```text
kleya-spaced serve --space <NAME> [--run-dir <DIR>] [--state-dir <DIR>]
                   [--system-node]
kleya-spaced worker
kleya-spaced revision
```

- `serve`: Serves one Space over loopback `NFSv3`, `kleyad` capability routing (`kleya/space/1`), and local `<run_dir>/caps/spaces/<space>.sock`. Default `state_dir`: `/var/lib/kleya/spaces` (`--system-node`), or `$HOME/.config/kleya/spaces`. The encrypted local store is in `<state_dir>/<space>/store/`, or where `<state_dir>/<space>/store-location.json` says. Exits `1` if it ends and [keeps the store](spaces.md#what-stays-on-a-host), so that systemd starts it again on a Node.
- `worker`: Executes one unmounted S3 operation (`init-check`, `init`, `gc`, `recover`, `verify-commit`, or what `members`, `revoke`, `rotate-keys` and `recover --lost-record` need: `access-read`, `access-search` and `access-replace`) over stdin/stdout JSON.
- `revision`: Prints the daemon build revision.

### `kleya-node-aws` (AWS EC2 compute provider plugin)

```text
kleya-node-aws
```

Line-delimited UTF-8 JSON-RPC (`node-provider/v1`) server over stdin/stdout invoked by `kleya`; writes JSON tracing logs to stderr (`RUST_LOG`, default `warn`).

### `kleya-enroll-aws` (AWS workload enrollment helper)

```text
kleya-enroll-aws
```

One-shot `enroll-provider/v1` helper invoked by remote `kleyad` on AWS EC2 `--enrollment secret` Nodes. Reads a single JSON `EnrollOpenRequest` line on stdin (`<= 64 KiB`), verifies local `IMDSv2` identity, calls AWS KMS `Decrypt`, and writes one `EnrollOpenResponse` (`secret` or `error`) JSON line to stdout.

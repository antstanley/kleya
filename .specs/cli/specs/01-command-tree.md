# 01 — Unified Command Tree and Stream Rules

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** cli

Every operator and agent workflow enters through `kleya` ([`crates/kleya-cli/src/clap_args.rs`](../../../crates/kleya-cli/src/clap_args.rs)). Commands are partitioned by whether they require a compute provider plugin so Spaces-only and bare-metal workflows never fail on absent cloud plugins.

---

## Subcommand groups and dependency requirements

| Group | Commands | Needs `kleya-node-<p>`? | Required daemon(s) |
|---|---|---|---|
| **Core daemon** | `kleya daemon status\|stop\|fingerprint` | No | Local `kleyad` |
| **Capabilities (local)** | `kleya cap list\|enable\|disable\|update` | No | Local `kleyad` (for `list`) |
| **Capabilities (remote)** | `kleya cap ... --node HANDLE` | Only if cloud lookup | Local `kleyad` + remote `kleyad` |
| **Compute providers** | `kleya node provider list\|enable\|disable\|update` | No | None |
| **Provider resources** | `kleya node provider setup\|teardown <provider>` | Yes | None |
| **Node lifecycle** | `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` | Yes (for cloud Nodes) | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Status** | `kleya status [HANDLE...] [--json]` | No | Local `kleyad` if a Node is paired + remote `kleyad`; `kleya-noded` and `kleya-spaced` for their parts |
| **Nodes execution** | `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Node revocation** | `kleya node revoke HANDLE [--spaces] [--json]` | Only if cloud lookup | Local `kleyad`; the Node is told if it can be reached. Ending its access to Spaces also needs `kleya-spaced`, the root key and the bucket of each |
| **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted or copied) |
| **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--mountpoint PATH \| --no-mount]` | Only if cloud lookup | Local `kleyad` + `kleya-spaced` with bucket access, remote `kleyad` + `kleya-spaced` |
| **Library (local)** | `kleya library check\|use\|run\|start-server`, `kleya library status --here` | No | None |
| **Library (Nodes)** | `kleya library attach\|detach\|status` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded`. `status` needs none of them if no Node is paired |
| **Self-update** | `kleya update [--check] [--yes] [--version V] [--pre] [--json]` | No | None (stops idle `kleyad`) |
| **Stored secrets** | `kleya creds store\|remove\|approve\|status` | No | None |
| **Local helpers** | `kleya config show\|path`, `kleya completions <shell>` | No | None |

---

## Stream and JSON contract

- Result payloads write exclusively to stdout; confirmation prompts, credential consent summaries, fingerprint instructions, and `tracing` logs write exclusively to stderr.
- `--json` emits versioned `CliEnvelope` objects (`{ "version": "1", ... }`) matching [`canonical-types.schema.json`](canonical-types.schema.json) (with `items` for list commands and `data` for single-record commands).
- `kleya node exec`, `kleya node harness`, and `kleya space exec` reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly, or `77` if the program on a Node failed after [memory ran out](../../nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory), unless its status is `75`.
- `kleya space sign-commit` implements `ssh-keygen -Y <sign|verify|check-novalidate|find-principals>` as a thin client over `caps/spaces/<space>.sock`, emitting OpenSSH `SSHSIG` armor on stdout and diagnostics on stderr. Git calls it as `kleya -Y ...`, see [the signing program](../../spaces/specs/02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj). It does not read the operator's configuration.
- Text lines, prompts and logs are escaped as described in [Text from other hosts](../../design-guidelines.md#text-from-other-hosts). `--json` writes the same characters as JSON `\u` escapes and loses nothing.
- Child bytes are written unchanged, including any control sequences: `kleya connect`, `kleya node exec`, `kleya node harness`, the step output of `kleya node apply`, and `kleya space exec`. An operator who does not trust the program on the other end redirects its output to a file.
- `kleya` validates a frame when it receives it: every `NodeFrame`, `BusResponse` (including the `CoreFrame` of a remote `kleyad`), `SpaceIpcResponse` and `NodeProviderResponse`. An invalid frame ends the command with `Io` (74), and is not taken for a daemon that is not running. Where a command goes on without the peer's consent, it counts as no confirmation: `kleya terminate` asks whether edits may be lost, and `kleya node revoke` exits with `76`. If the answer of a compute provider to `launch` or `terminate` is missing or invalid, the message says that the Node may be running or gone all the same.

---

## Provider setup

```text
kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
                                     [--space-access BUCKET/PREFIX]... [--account ID]
                                     [--dry-run] [--yes] [--json]
kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]...
                                     [--delete-space-bucket NAME] [--delete-enrollment-key]
                                     [--account ID] [--dry-run] [--yes] [--json]
```

`setup` makes what Nodes need in the account of the operator, and `teardown` removes it. `--profile` and `--region` are the global flags. With them, no config file is needed. `--region` is the region of the Nodes, and `--space-region` that of the bucket for Spaces. The words "bucket" and "account" mean what the provider says they mean. A bucket, prefix or Space name with any other character than those of [`SpaceAccess` and `SetupSpec`](../../nodes/specs/canonical-types.schema.json) is refused before the plugin starts, so none can put a wildcard into a policy. A provider without setup answers `config-invalid`, and the command exits `2`.

1. **Plan.** `kleya` starts the plugin and sends `setup-plan`. The plugin reads the account and answers with a `SetupPlan`: the account and region, the caller, and one `SetupStep` for each resource, in the order in which they are carried out. Reading changes nothing.
2. **Show.** `kleya` prints the plan to stderr, and to stdout with `--dry-run`, unless `--json` needs stdout. Each line has the action, the kind, the name and what changes. Actions are `create`, `update`, `keep`, `delete` and `conflict`. A plan with an action that does not belong to the command, such as `delete` in a setup, is refused with exit `2` before it is shown. Steps that cost money while idle say so.
3. **Stop on conflict.** A plan with a `conflict` is never applied. The command exits `2`, and the plan names each such resource, why it is not kleya's, and what the operator can do.
4. **Confirm.** The question names what it does (`make 2 changes` or `remove 5 resources`), the account and the region, and defaults to no. What was typed before it appeared does not count. `--yes` answers it, but only if the account is pinned by `--account` or `[providers.<name>] account_id`; otherwise the command exits `2` before it starts the plugin. A plan without changes asks nothing and exits `0`. Without a terminal and without `--yes` the command exits `2` and changes nothing.
5. **Apply.** `kleya` sends one `setup-step` for each step that changes something, in order, and prints a line on stderr when it is done. A step that finds its work already done, because another operator was faster, is done too. A step that answers `pending` is sent again after `SETUP_STEP_POLL_SECONDS` (5), for at most `SETUP_STEP_WAIT_SECONDS_MAX` (1,800).
6. **Finish.** One line on stdout says how many changes were made. The lines of the plugin on what to do next go to stderr. A plugin does not know which configuration file `kleya` has read, so it speaks of "the configuration file of kleya". Before the lines after a setup, `kleya` names that file, or `~/.config/kleya/config.toml` with the home directory written out if there is none. It adds that other commands need `--config` or `KLEYA_CONFIG` if they would not find the file by themselves. `teardown` first names there each resource that stays, with what it costs.

**Pinned account.** `--account` and `account_id` must agree if both are given. The plugin compares the pin with the account of its credentials before any other call and refuses a difference with `config-invalid`. `account_id` also applies to `launch`, `list` and `terminate`.

**Interruption and failure.** The first step that fails ends the command. It names the step, says how many changes were made or resources removed, and repeats the command that continues. Nothing is rolled back. A repeated command plans again from what exists, so what a setup finished becomes `keep`, and what a teardown removed is no longer in the plan. SIGINT ends the wait and starts no further step. A call that the provider has already accepted takes effect. If the plugin still says within two seconds why the interrupted step failed, `kleya` prints that on stderr.

**What `teardown` does not do.** It refuses with exit `2` while the region has Nodes that kleya manages and that are not `terminated`, and names them. It does the same for an instance that kleya did not start, if that uses the role of the Nodes. If it cannot list them, it fails. A Node that somebody launches during the teardown can come up without its role; `kleya terminate` removes it. Without `--delete-enrollment-key` it keeps the key. It never deletes a bucket for Spaces unless `--delete-space-bucket` names it, and never one that holds anything: the operator empties it first, with other tools. `--yes` stands for neither flag. With `--space-access` it removes only that access and nothing else, also while Nodes run, and refuses the two `--delete-*` flags. A resource that the operator names and that does not exist is a `keep` step that says so.

**The way back.** At the end, `teardown` prints the `setup` command that makes again what was removed. It does so also after a failure or SIGINT once something is gone or may be, because the next plan no longer has it.

**JSON.** With `--json`, stdout carries one `SetupReport` in a `data` envelope: the plan, and the outcome of each step that changes something. It is printed also after a conflict, a declined question, a failed step and SIGINT, with `not-started` for each step that was not sent. `pending` stands for a step whose end `kleya` did not learn. If nobody could be asked, `result` is `planned`. If no plan could be made, stdout stays empty. Everything else goes to stderr.

---

## Status of all hosts

`kleya status [HANDLE...] [--json]` shows how this host and the Nodes that it has paired are now. It needs no provider and no cloud credentials. Without a `HANDLE` it covers this host and every `paired` binding, with one only the Nodes named. A `pending` or `revoked` binding is left out. On a Node, which has paired nobody, it shows that Node itself. It changes nothing.

```text
$ kleya status
problem	this-host	disk of /home/me: 3.9 GiB of 100 GiB free. Delete what is not needed, for example the output of old builds
problem	dev	space 'work': access ends in 1h 40m. Before that, run kleya space attach work --node dev with every --ws, or the --shared-write, that it should have
unknown	dev-3	did not answer within 15 s. It may be starting, stopped or gone. 'kleya list --provider aws' shows its state. 'kleya terminate dev-3 --provider aws' with the --region and --profile of its launch removes the record if it is gone, and asks before it ends one that is not
host	this-host	problem	disk 97%	memory 48%	load 2.1/10	-
host	dev	problem	disk 61%	memory 71%	load 14.2/16	3 sessions
host	dev-2	ok	disk 22%	memory 12%	load 0.1/8	idle
host	dev-3	unknown	-	-	-	-
space	this-host	work	9h 5m left	main clean
space	dev	work	1h 40m left	api pending 3 files, web clean
$ echo $?
1
```

The first word of a line says what it is. All `problem` lines come first, then all `unknown` lines, then the hosts, then the Spaces. If there is nothing to report, the output begins with the hosts. Hosts are in the order of their names, with this host first. Columns are separated by single tabs, and `-` stands for something that is not known or does not apply. The disk column shows the volume with the smallest share free. The last column has the running work of a Node, and is `-` for this host.

The fourth column of a `space` line is the time for which the host still has access. It is `ended` if the access has ended and a local store is kept, `stopped` if a store is kept and no daemon runs, and `-` for a daemon without a Space. The fifth has the workspaces that the host holds, with their state and how many files are not stored, and ends with `shared data outdated` if the host is [too old for the format of the Space](../../spaces/specs/03-sparse-storage-and-s3.md#format-of-the-shared-data).

**Names.** A machine that is paired under several names is asked once, under the first name that it accepts, and has one line. `other_names` in `--json` has the others. An alias is only shown if a printed command can use it. The host ID stands for one that is `this-host`, the word for this host, for one that begins with `-`, and for one that is also the host ID of another binding, because every command would take it for that one.

### What is a problem

| `kind` | Condition |
|---|---|
| `disk` | Of a volume, less than `STATUS_DISK_FREE_PERCENT_MIN` (10) percent and less than `STATUS_DISK_FREE_BYTES_MIN` (20 GiB) is free |
| `memory` | On Linux, less than `STATUS_MEMORY_FREE_PERCENT_MIN` (10) percent is free |
| `access-ends` | The grant of a Space ends in less than `STATUS_END_SECONDS` (7,200), or has ended while the daemon still holds a local store |
| `credentials-end` | The [credentials for the MCP servers of a Library](../../11-credentials-and-sso.md#credentials-for-the-servers-of-a-library) on a Node end in less than `STATUS_END_SECONDS`. Or they have ended, and nobody has sent or revoked any since, or changed the Library |
| `bucket` | A Space with access has heard nothing complete from its bucket for `STATUS_BUCKET_SILENT_SECONDS` (300) or longer, and its daemon names an error or says that the shared data is `incomplete`. Not if it is `outdated`, because the host reaches the bucket and applies nothing on purpose |
| `edits` | A workspace is `failing`, `paused`, `fenced` or `suspended`; the shared data is `failing`; edits are in quarantine that are not restored; a retained store may have edits that are not stored; a [local copy](../../spaces/specs/08-local-copy.md) is `failing`, `failed`, `kept`, or `left` without access or with an error, or lacks a workspace that could not be copied in; `lost_writes` is set; or `refused_writes` is not empty |
| `mount` | A Space with access has a mountpoint and is not mounted, or `stuck_mount` is set |
| `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused, or the shared data of a Space is `outdated` |
| `not-ready` | The Node refuses programs. The text has its [reason](../../nodes/specs/01-protocol-and-readiness.md#why-a-node-is-not-ready) |
| `nodes-stopped` | On a Node, `kleya-noded` is not registered |

The line about `refused_writes` names files only for this host. For a Node it has only their number and names `kleya space status`, because the names are a text from the Node.

The text of each names the command that helps, if there is one. Only a Node that did not answer may be gone, so only then the line names `kleya terminate`, which finds that out from the provider. For a Node that was enrolled by hand it names `kleya node revoke`, and says that it cannot be undone. An access that a daemon no longer has may also have been revoked on purpose, and the line says so. For a Space that a Node has without a mount, the command to renew the access has `--no-mount`. For one that a host has as a local copy, it has `--copy`. If files of a copy are `left` and there is no access, one attach goes on with them and with the kept store, so the line about them stands for those about the access and the store. `pending` and `flushing` are normal, because every edit is flushed soon. Load is shown and is never a problem: a Node is there to be busy. A `kleya-spaced` of another build is shown in `--json` only, because a mounted Space [keeps the build that it was mounted with](../../core/specs/04-supervision-and-updates.md). So is a `kleyad` of another build that `kleya status` finds on the Node that it runs on, because the commands there are not refused.

**A bucket that is silent.** `kleya-spaced` looks at its bucket every `SHARED_POLL_SECONDS` (30), with or without a mount and also if there is nothing to store. `last_applied_at` of the shared data is the time at which it last succeeded, or the begin of the grant if it never did. On a host with a mount that may only contribute, it is [the earlier of two times](../../spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping), so that a failure of one half shows. While an expired login or a broken network stops this, `state` stays `clean` until there is something to store. That is why the age of `last_applied_at` decides, and not `state`. Only `incomplete` says that the bucket answers and lacks commits, so the line is about these and not about the network. Without an error the reason is not known, for example just after a laptop has woken up, and the line is an `unknown` one. A pass that is `publishing` is given its time, but after `STATUS_PUBLISHING_SECONDS_MAX` (3,600) the line is an `unknown` one, because a bucket that takes a request and never answers looks the same.

The line has the [reason that the daemon names](../../spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping), and for this host the command that renews an expired login. For a Node, whose text is a claim, it has only the kind of the reason, and says how to give the Node access again.

**A clock that is wrong.** The time left is counted by the clock of this host, which has signed the grants that it gave. A grant or a contact with the bucket that begins more than `RECORD_TIME_SKEW_SECONDS` (300) in the future is an `unknown` line that names the clock, and not a Space that is well.

A fact that a host should have given and did not, such as its disk or the status of one Space, is an `unknown` line of its own. The other facts of that host are shown. A binding that cannot be read is an `unknown` host.

### Asking

`kleya` asks up to `NODES_ASKED_AT_ONCE` (16) Nodes at the same time, and gives each `NODES_ASKED_SECONDS` (15) for everything. What has arrived by then counts, and the rest is `unknown`. After `NODE_WAIT_HINT_SECONDS` (3), stderr names the Nodes that it still waits for, once. The output is printed when all have answered or their time is over, so that problems can come first. The requests to one Node are, over `kleya/core/1`:

1. `Park`, admitting another revision. The answer has the revision of `kleyad`. If it is another one, nothing more is asked, because the Node would be refused, and the `problem` line names `kleya node update`.
2. `ListCapabilities`, for the revisions and the Spaces with a running daemon.
3. `Status` to each Space listed, and to each Space configured on this host. The latter finds a Space whose daemon should run and does not: `kleyad` answers `io` for it and not `not-found`. At most `STATUS_SPACES_MAX` (16) Spaces are asked, those with a daemon first. A line says how many were left out.
4. `health` to `kleya-noded`, if it is registered and of the same build. This comes last: `kleyad` cannot know whether a request to a capability only asks, so it finishes one even if the asker has left, and serves nobody else for this Node meanwhile. A `kleya-noded` that hangs would hide the Spaces.

This works on a Node that is not ready, starts no program except the readiness command that a Node may be configured with, and does not wait for a session of `kleya/node/1`.

**This host** is measured by `kleya` itself with the same code as [on a Node](../../nodes/specs/01-protocol-and-readiness.md#health), within `HEALTH_MEASURE_SECONDS` (3): the volumes of the home directory and `/tmp`, the memory and the load. Its Spaces are those that are registered with `kleyad`, have a control socket or have left a local store, at most `STATUS_SPACES_MAX`. If no daemon runs, `kleya` reads `store.json`, as `kleya space status` does. The store is where this host [has recorded it](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store). If that place is missing, for example because its disk is not connected, the Space has an `unknown` line that says what to do. The disk of a store at another place is not measured. `kleyad` is asked if it runs, and started only if there is a Node to ask. If it is of another build than `kleya`, the line says `kleya daemon stop`, after which the next command starts the new one, and no Node is asked. A shell on a Node that lacks `KLEYA_RUNTIME_DIR` finds no daemons; an `unknown` line then says how to set it.

### Exit code

| Result | Exit |
|---|---|
| Everything was asked, and there is no problem | `0` |
| At least one problem, also if something else could not be asked | `1` |
| No problem was found, but there is at least one `unknown` | `74` |
| A `HANDLE` is not paired | `3`, or `2` if it is revoked. Nothing is asked |
| The output cannot be written | `74` |
| SIGINT. Nothing is printed on stdout, unless printing had begun | `130` |

`--json` emits an `items` envelope with one [`HostStatus`](canonical-types.schema.json) for each host, also with `1` and `74`. It has the problems, all measured values, every workspace, and times as Unix seconds.

### What a Node can do

Everything in the answer is a claim of the Node. A Node can hide a problem or invent one. So nothing in Kleya acts on the answer, and the output is no proof that a Node is safe or that edits are stored: `kleya terminate` still asks each Space to unmount.

- **No command from a claim.** A printed command contains only names that this host has itself, quoted for the shell. A Space that is not configured on this host appears in no command. The grant in `Status` is not checked, because that needs the root key. The line about access therefore never repeats the workspaces or the `--shared-write` that the Node says it has: an operator who copies the command would otherwise give a Node what it asks for. It says instead that every `--ws` has to be given, because each attach replaces the last grant.
- **Marked.** A text from the Node only follows words of `kleya` that say what it is, because agents act on these lines. The text of `stuck_mount`, which ends with a command, is shown for this host only, and whole. For a Node, the line names `kleya space status`.
- **Bounded.** An answer has at most the size of a frame. One that is too large, not valid or for another Space is `unknown` for that part. Percentages are computed by `kleya`. A text from the Node, such as a reason, is cut after `REMOTE_REASON_CHARS_MAX` (200) characters and [escaped](../../design-guidelines.md#text-from-other-hosts). A `space` line names at most `STATUS_WORKSPACES_SHOWN` (8) workspaces and the number of the others.
- **Its own lines only.** Names of Nodes are those of this host, so a Node cannot speak for another.

**Who may ask.** Only the paired controller of a Node, over `kleya/core/1`, and programs of the same user on the Node. The other hosts of a Space learn nothing from this: disk, memory, load, the number of programs, builds and the names of Nodes are never sent over `kleya/space/1` and never stored in a bucket.

---

## Node revocation

`kleya node revoke HANDLE [--spaces] [--json]` stops this host trusting a Node, and can end its access to Spaces as well. The Node's own revocation comes first and needs only the local `kleyad`; the Node may be offline. It also accepts a handle that is already revoked, which is how the notice to the Node is retried. A handle that is still `pending` here is revoked if `kleyad` has already paired it.

1. Mark as `revoked` every `paired` binding in `~/.config/kleya/bindings/` with the same `node_endpoint`.
2. Send `RevokeHost` to `kleyad`, starting it if needed, and print `revoked node '<host_id>' (closed <N> sessions)`. This happens even if step 1 failed.
3. Unless `revoke_acknowledged` is already set, send the notice (`CoreFrame::Revoke`). On success, store the updated binding and print `node acknowledged the revocation`. On failure, print the reason. The outcome is known and printed at this point, and nothing that follows changes it.
4. Name the [stored secrets that the Node got](../../11-credentials-and-sso.md#deliveries-of-stored-secrets) on stderr, or say that the list is not complete. Only their issuers can end them. This changes no exit code.
5. See to the [Spaces of the Node](#spaces-of-the-node).

| Outcome of the Node's own revocation | stdout | Exit |
|---|---|---|
| Revoked here, and the Node acknowledged now or earlier | Both lines | `0`, or `1` for its Spaces (see below) |
| Revoked here, but the Node did not acknowledge | First line only | `76` (`RevokeNotAcknowledged`) |
| A binding could not be stored, or `kleyad` did not confirm | First line only if `kleyad` confirmed | `74` (`Io`) |
| The Node was never paired | None | `2` (`ConfigInvalid`) |

For `76`, stderr gives the reason, says that this host no longer trusts the Node, and names the command to repeat. For `74`, stderr says which step failed. If `kleyad` did not confirm, it also says that sessions may still be open and that `kleya daemon stop` closes them. With `--json`, stdout carries one `NodeRevocation` in a `data` envelope for the first two outcomes and nothing otherwise. It is printed at the end, and the lines of the text form go to stderr.

If a binding could not be stored, the notice is not sent. The operator repeats the command, which does what is still missing.

Writes to the binding store take an exclusive lock on `bindings/lock` and never replace a `revoked` binding with another state under the same `nonce`. A command that was running when the Node was revoked cannot restore it.

### Spaces of the Node

A revoked Node keeps its [Space grants](../../spaces/specs/04-mesh-and-credentials.md) until they expire. Step 5 therefore looks at the Spaces that are configured on this host, after every outcome except `2`, also if `kleyad` did not confirm.

| Called | What happens |
|---|---|
| stdin and stderr are terminals | Look for the Node in each Space, and ask once for all Spaces in which it has access |
| With `--spaces` | Look for the Node in each Space, and end its access without a question. This is the operator's consent, with or without a terminal and with or without `--json` |
| Otherwise | Contact and unlock nothing. If a Space is configured, stderr says that the grants are still valid and names `--spaces` and `kleya space revoke <space> --node HANDLE` |

1. **Look.** One Space after another, unlock its root key and read its members as [`kleya space members`](../../spaces/specs/06-ipc-and-daemon.md#revoking-access-and-rotating-keys) does, for at most `REVOKE_SPACE_CHECK_TIMEOUT_SECONDS` (60) each. The Node has access if it is listed as a live member. If it is not listed, but a record that cannot be read may be its own or the list is cut short, the Space counts as not checked. Access records in conflict do not matter here, because a revocation ends the conflict. If an access record is lost, a presence or lease under its keys cannot be read, and the Space then counts as not checked until the record is [replaced](../../spaces/specs/06-ipc-and-daemon.md#replacing-a-lost-access-record). That ends the Node's access as well.
2. **Ask.** The question goes to stderr, names the Node with its full endpoint ID and every Space in which it has access, says what is lost and that the keys change, and defaults to no. It is not asked if there is no such Space. It waits for at most `REVOKE_SPACES_PROMPT_TIMEOUT_SECONDS` (60), and input typed before it appeared does not count.
3. **End.** One Space after another, do what `kleya space revoke <space> --node HANDLE` does after its own yes, through the same code, for at most `REVOKE_SPACE_CHANGE_TIMEOUT_SECONDS` (300) each. `--allow-undelivered` is never implied: a Space in which another live member could not get the new keys stays unchanged. The yes counts for exactly the Spaces that the question named, or with `--spaces` for those that the search found: also for one that the Node has unmounted since, because it still holds its grant there, and not for one that it has entered since.

```text
node 'dev' (3f9c…e1) still has access to Spaces 'docs', 'work'. End that and change the keys of each? Edits that the Node has not stored will not be accepted. [y/N] (60 s, then no)
```

The keys of a Space in which the Node is not listed never change. It can still hold a grant there, for example because it unmounted the Space cleanly. A Space that fails does not stop the others. stderr names every Space that was not completely revoked, with the reason and the command that does it by hand.

| `outcome` in `NodeRevocation.spaces` | Meaning |
|---|---|
| `revoked` | Its access has ended and nothing is left to do |
| `steps-left` | Its access has ended, and `kleya space revoke` would exit `1`: stderr names a step that is left |
| `not-listed` | The Node is no live member that the store shows. Nothing was changed |
| `unchecked` | It is not known whether the Node has access: the root key could not be unlocked, the store did not answer, or a record could not be read. Nothing was changed |
| `not-revoked` | The Node has access, and nothing was changed. `reason` says why |
| `unknown` | The worker was asked to store the change, and it is not known whether that is or will be in force |

When the time for a change is over, the outcome says what is known by then: `not-revoked` if nothing had been stored, `unknown` if the worker had been asked to store it, and `steps-left` if it was in force.

`spaces` is null without `--spaces`, and if the configured Spaces cannot be listed. If the Node's own revocation ends with `74`, there is no document, and stderr alone says what became of each Space: `revoked <endpoint> from Space '<space>'`, or the line that names the command for it.

**Exit code.** The first row that applies decides:

| Situation | Exit |
|---|---|
| The Node's own revocation ended with `74` or `76` | That code, whatever became of the Spaces |
| The operator agreed, on the terminal or with `--spaces`, and a Space ended as anything but `revoked` or `not-listed`, or the Spaces cannot be listed | `1` |
| The result could not be written | `74` |
| Anything else, also if the operator declined or gave no answer in time | `0` |

**SIGINT** ends the notice of step 3, the search, the unlocking of a key and the question, which it answers with no. A change that the worker has been asked to store is waited for as `kleya space revoke` does. No further Space is changed, and the Spaces that are left are named. What was done stays done, and the table above decides the exit code.

A key store that waits for its user, such as 1Password, is given up when the time is over. A program that it has started may stay until its user answers, and its answer is dropped.

---

## Library

```text
kleya library check <LIBRARY> [--json]
kleya library attach <LIBRARY> --node HANDLE... [--dry-run] [--force] [--json]
kleya library detach --node HANDLE... [--dry-run] [--force] [--json]
kleya library use <LIBRARY> [--project[=DIR]] [--harness NAME]... [--follow-links]
                  [--dry-run] [--force] [--json]
kleya library use --none [--project[=DIR]] [--dry-run] [--force] [--json]
kleya library run <LIBRARY> [--without-skills] -- <HARNESS> [ARG]...
kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]
kleya library creds sync <LIBRARY> --node HANDLE [--ttl-hours HOURS]
kleya library creds revoke --node HANDLE
```

`<LIBRARY>` is the name of a [Library](../../nodes/specs/06-library.md) in `~/.config/kleya/libraries/`, or a path that contains a `/`. `--node` is given once for each Node.

| Command | Effect |
|---|---|
| `check` | Validate the Library and print its digest, its skills, every command, URL, header name and credential, where each harness gets them, and what deserves a look. Contacts no other host |
| `attach` | Install or update the Library. Does nothing if the Node has it unchanged |
| `detach` | Remove it |
| `use` | Install, replace or remove a Library [on this machine](04-local-library.md), for the user or for one project |
| `run` | Start a harness here with a Library that [only this process has](04-local-library.md#starting-a-harness-without-files) |
| `status` | State of this machine, of the project of the current directory, and of every paired Node, or of each named Node only |
| `creds sync` | Send the [credentials of the MCP servers](../../11-credentials-and-sso.md#credentials-for-the-servers-of-a-library) to one Node |
| `creds revoke` | Wipe them there |

`attach` and `detach` resolve every handle first, and then treat the Nodes one after another. A failure does not stop the next. For each Node, stdout gets one row with the outcome (`planned`, `unchanged`, `changed`, `refused` or `failed`), and one for each item that is changed or in conflict, with the reason, and for each server whose command or credential is missing. `--dry-run` prints the same and changes nothing. A report that does not fit the request, such as another digest after an attach, or a change that was made in spite of a conflict, counts as a failure of the Node.

If credentials are still needed, stderr of `attach` names the `creds sync` command. `status` has a row `credentials-until` with the time at which the Node wipes those that it has.

`creds sync` reads the Library once. It asks the Node for the digest of its Library before the first question, and refuses if that is another one. The Node checks it again when the values arrive, and does not take them if its Library has changed since. `creds sync` and `creds revoke` have no `--json`. They take one Node, because a consent is for one.

| Situation | Exit |
|---|---|
| Done, and nothing is left to do. Also a `--dry-run` without a conflict | `0` |
| `attach`, `use`: the Library is in force, but a command is missing, a credential has no value, or a server was left out for lack of one | `1` |
| `status`: a Node, this machine or a project is neither `current` nor `unreachable`, or has a missing command or credential. `none` counts only for a Node that was named, and for this machine with `--here` | `1` |
| Invalid Library, conflict, or changed items without `--force`. With `--project`, also a directory that cannot be a project, or a history that cannot be searched | `2` |
| `creds sync`: the Node has none or another version of the Library, a name has no source, a value cannot go where the Library puts it, or `--ttl-hours` is out of range | `2` |
| `creds sync`: declined or interrupted at the question, or no terminal to ask at and no [approval](../../11-credentials-and-sso.md#approval-for-mcp-servers) for all of it | `10` |
| A Node did not answer, or a write failed there. `creds`: the Node did not take or wipe the credentials | `74` |
| `use`, `run`: a question about secrets was declined, or could not be asked. Nothing is changed, and no program is started | `10` |
| `use`: another command changes the set, or a write failed and the earlier state is back | `74` |

If the `mcp.json` of Kiro is not strict JSON, because of a comment, a trailing comma or a byte order mark, one engine of Kiro ignores all of it and starts none of its servers. The harness has another engine that reads it, so this is neither a conflict nor a part of the state or the exit code. The report names the file in `loose_files`. In a project, where the whole file is that of Kleya, it is `modified` as well, and only `status` warns. Otherwise `attach`, `use`, `status` and a launch with a Library warn on stderr, with the file and what to do.

If Nodes end differently, the first of `74`, `2` and `1` that occurred is the exit code. SIGINT starts no further Node and exits with `130`. With `--json`, stdout then has the Nodes that were done before, if there are any. A Node that has the whole bundle completes the change on its own, and `status` shows the result.

`kleya library run` returns the status of the harness. If a harness or Library is refused, it exits `2` and starts nothing.

`kleya library start-server <SET> <SERVER>` is for the entries that `use` and `run` write, and `--help` does not list it. It replaces itself with the [server](04-local-library.md#credentials-for-mcp-servers). If it cannot, it exits `2`, or `10` if macOS would have to ask, and stdout stays empty.

---

## Assumptions and open questions

**Assumptions**

- Operators installing `kleya` on remote Nodes also have `/usr/local/bin/kleya` available so coding agents running inside a Node can invoke `kleya space status`, `kleya space artifact publish`, `kleya space verify-commit`, and `kleya space sign-commit` directly.

**Decisions**

- *Rename `kleya remote` to `kleya node` and drop legacy SSH/template verbs.* **Align CLI verbs with the `Nodes` capability name and remove SSH-only surface.** Eliminates duplicate launch/connect paths and keeps CLI help focused on Kleya's post-quantum transport and capabilities.
- *Separate exit code for an unacknowledged revocation.* **`76`, not `0` or `74`.** A script must be able to tell "this host no longer trusts the Node" from "nothing is certain", and must not read a partial result as complete.
- *Offer to end the access to Spaces.* **`kleya node revoke` asks, and `--spaces` answers in advance.** An operator who stops trusting a Node seldom wants it to go on reading and writing their Spaces, and a hint is easily missed. It is not done silently, because it interrupts the work of the Node, changes keys, and may ask for a root key.
- *The Node first.* **The offer comes after the Node's own revocation is over, and cannot change its outcome.** A locked key store or an unreachable bucket must not delay or hide it.
- *One question for all Spaces.* **The Spaces are searched before the question.** The operator decides about the Node once, and sees where it has access. `kleya space revoke` handles a single Space.
- *Leave Spaces alone in which the Node is not listed.* **Name them with the command instead.** A change of keys interrupts every host that cannot be told, and the operator can judge whether the Node was ever attached there.
- *One exit code for two results.* **The Node's code wins, and `1` stands for the Spaces.** `76` stays visible to scripts that know it. `0` after a yes means that its access has ended in every Space in which it was found, and that every other one was read and did not list it. A script that needs both results reads `spaces` in the JSON document.
- *An interrupted or declined question is no failure.* **It leaves the Node's exit code.** The command has done all that it was certain to be asked for.
- *A command of its own.* **`kleya status`, not an option of `kleya list`.** `list` asks one provider, needs its login, and its rows are instances. The hosts here are those that are paired, some without a provider, and one is the operator's own machine. An option would change the meaning, the columns, the JSON and the exit codes of `list`.
- *`1` wins over `74`.* **A known problem is never hidden behind a Node that does not answer.** A script may take `74` for a passing fault and ask again later. A spot Node that is gone would then hide a full disk for as long as nobody forgets it. `1` always means that there is something to read, and the output and `--json` name what could not be asked too.
- *This host belongs in it.* **Its disk and its own grant end the work too.** The local store of a Space is on it, and the mount of the owner ends after 24 hours like any other.
- *Two conditions for a disk.* **A share and an amount.** 10 % of 2 TB is plenty, and 20 GiB is more than some Nodes have in all.
- *Five minutes without the bucket.* **Four polls that each run into their time limit, and some more.** One lost request is no problem, and an expired login is seen long before the grant ends.
- *Fixed limits.* **No setting.** The exact values are in `--json` for a script with other needs.
- *Count of sessions.* **No names of programs.** An argument can contain a secret.
- *Memory of macOS.* **Shown, and never a problem.** macOS compresses memory and swaps before it ends a program, so a low share says little there.

- *Plan, then ask, then apply.* **The plan is made by the plugin and shown by `kleya`.** Only the plugin has the cloud SDK. Only `kleya` has the terminal. One plugin process serves the whole command, so the plan that is applied is the one that was shown.
- *One request for each step.* **`node-provider/v1` has one reply for each request.** Progress and SIGINT then work without a new kind of message.
- *No lock between operators.* **Two setups may run at once.** Each step reads the resource again, and every create call either fails for the second caller or, for the KMS key, leaves a spare that the same step removes. A lock would need a resource of its own and a rule for a holder that died.
- *`--yes` needs a pinned account.* **A script must say which account it means.** On a terminal the question shows the account. Without the question nobody would see that a profile points elsewhere.

**Open questions**

- (None at this stage.)

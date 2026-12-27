# 01 — Unified Command Tree and Stream Rules

**Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** cli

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
| **Nodes execution** | `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Node revocation** | `kleya node revoke HANDLE [--spaces] [--json]` | Only if cloud lookup | Local `kleyad`; the Node is told if it can be reached. Ending its access to Spaces also needs `kleya-spaced`, the root key and the bucket of each |
| **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |
| **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--mountpoint PATH \| --no-mount]` | Only if cloud lookup | Local `kleyad` + `kleya-spaced` with bucket access, remote `kleyad` + `kleya-spaced` |
| **Self-update** | `kleya update [--check] [--yes] [--version V] [--pre] [--json]` | No | None (stops idle `kleyad`) |
| **Stored secrets** | `kleya creds store\|remove\|status` | No | None |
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

- *Plan, then ask, then apply.* **The plan is made by the plugin and shown by `kleya`.** Only the plugin has the cloud SDK. Only `kleya` has the terminal. One plugin process serves the whole command, so the plan that is applied is the one that was shown.
- *One request for each step.* **`node-provider/v1` has one reply for each request.** Progress and SIGINT then work without a new kind of message.
- *No lock between operators.* **Two setups may run at once.** Each step reads the resource again, and every create call either fails for the second caller or, for the KMS key, leaves a spare that the same step removes. A lock would need a resource of its own and a rule for a holder that died.
- *`--yes` needs a pinned account.* **A script must say which account it means.** On a terminal the question shows the account. Without the question nobody would see that a profile points elsewhere.

**Open questions**

- (None at this stage.)

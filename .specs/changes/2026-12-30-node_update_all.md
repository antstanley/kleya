# Change: Update all of Kleya on a Node with one command

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** Kleya maintainers · **Target:** cli, core

`kleya node update HANDLE` will bring every Kleya binary that a Node has to the build of this `kleya`, and not only `kleyad` and `kleya-noded`. The Node will say which system it has and which binaries. `kleya` will then download the files for it from its own release, check them, and push only those that differ. So a Mac can update a Linux Node without any option. For a development build, `--from DIR` names a directory with the binaries. The command shows a plan and asks before it changes anything. It never ends a mounted Space: it says which ones go on with the earlier `kleya-spaced`, and how to move them.

---

## Motivation

`kleya node update` replaces two of the binaries on a Node. The `kleya` that programs on the Node use stays at the build of the launch, and so does `kleya-spaced`. Some features then fail until the Node is launched again, such as [secrets for a program](../11-credentials-and-sso.md#secrets-for-programs) with `--space`, and a Space gets a newer `kleya-spaced` only with a second command.

Both commands send files from the operator's own machine. On a Mac these do not run on a Linux Node. The operator has to download two archives, unpack them and name each file. For `kleya-spaced` there is not even an option, so `kleya cap update spaces --node` fails from a Mac. All of this happens after each `kleya update`, because a Node of another build refuses every other command.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md) | New section "Updating a Node"; `kleya cap enable --node` installs only what is missing; `kleya cap update` loses `--node`; the `revision` argument of all binaries |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | `ListBinaries`, `InstallProgram`, the check of a pushed binary before it is used |
| [`core/specs/02-transport-and-alpn-router.md`](../core/specs/02-transport-and-alpn-router.md) | `ListBinaries` is admitted for a Node of another revision |
| [`core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md) | The same, and what becomes of the new requests when the client goes away |
| [`core/specs/01-identity-and-enrollment.md`](../core/specs/01-identity-and-enrollment.md) | `InstallProgram` in the table on revocation |
| [`02-cli-surface.md`](../02-cli-surface.md) | The two commands |
| [`07-error-model.md`](../07-error-model.md) | Exit codes of `kleya node update` |
| [`08-testing.md`](../08-testing.md) | The tests |
| [`core/specs/canonical-types.schema.json`](../core/specs/canonical-types.schema.json), [`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/getting-started.md`](../../docs/getting-started.md#6-update-kleya), [`docs/nodes.md`](../../docs/nodes.md#updating-revoking-and-terminating-nodes), [`docs/capabilities.md`](../../docs/capabilities.md), [`docs/cli-reference.md`](../../docs/cli-reference.md#kleya-node-update), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/credentials.md`](../../docs/credentials.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/cli/specs/02-capability-lifecycle.md` → Release binaries (Add)

After the item on `--version`:

> - Every release binary also answers the single argument `revision` with its build revision and exits 0. A Node uses this to check a pushed binary [before it is used](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1).
> - A release also publishes each binary as a file of its own, `<binary>-<target>`, for all three targets. Its digest is in `blake3.sum`. [`kleya node update`](#updating-a-node) uses these files.

### `.specs/cli/specs/02-capability-lifecycle.md` → Updating a Node (Add)

A new section after "Local and remote lifecycle operations". It replaces item 6 of that section, which is [removed](#specsclispecs02-capability-lifecyclemd--local-and-remote-lifecycle-operations-remove).

> ## Updating a Node
>
> ```text
> kleya node update HANDLE [--from DIR] [--dry-run] [--yes] [--json]
> ```
>
> The command brings the release binaries that a paired Node has to the build of this `kleya`. It works whatever revision the Node runs and needs no override. It installs nothing that the Node does not have: that is what `kleya cap enable <cap> --node` does.
>
> ### Preparation
>
> 1. **This host.** The binding must be `paired`, otherwise `ConfigInvalid` (2). The local `kleyad` must run the revision of `kleya`, otherwise `Io` (74), which names `kleya daemon stop`.
> 2. **The Node.** `Park` returns its revision and its target. `ListBinaries` returns the digest of each release binary there, the daemons that run and their builds, and what stands in the way of a replacement.
> 3. **The files**, from one of two places:
>
>    | Called | Source |
>    |---|---|
>    | With `--from DIR` | `DIR/<binary>`, such as the output directory of `cargo build`. Each file must be a regular file of 1 to 268,435,456 bytes, in the executable format of the Node's system and for its processor |
>    | Without | The release of this `kleya`, found as for the [first boot](../cli/specs/02-capability-lifecycle.md#first-boot-digests): the release `v<its own version>`, if its commit is that of this `kleya`. `blake3.sum` of the release has the digest of each `<binary>-<target>` |
>
>    A development build without `--from` is `ConfigInvalid` (2), and so is a Node with a target that no release has. The message says which target the Node has and names `--from`. `bin_dir` and `[providers.<name>.artifacts]` are never used.
> 4. **The plan.** Each binary that the Node has gets one of three actions:
>
>    | Action | When |
>    |---|---|
>    | `unchanged` | The file has the digest of the new one. For `kleyad` and `kleya-noded`, the running daemon must also have the revision of this `kleya`. Otherwise it is replaced again, which restarts it |
>    | `stage-only` | The file differs, and a running daemon will go on with the earlier one. This is so for `kleya-spaced` while a Space runs on the Node. It is also so for a `kleya-noded` that `kleyad` there [cannot restart](#nodes-that-were-enrolled-by-hand), for which only the digest counts |
>    | `replace` | In every other case |
>
> Everything that can be refused is refused here, with all binaries that it concerns in one message. If a file for a binary of the Node is missing or does not fit, the command returns `ConfigInvalid` (2). The same holds if `kleyad` cannot replace a binary there, for example because its directory belongs to root. If the release cannot be read or lacks a file, it returns `Io` (74).
>
> ### Plan and question
>
> ```text
> $ kleya node update dev
> dev (i-0123456789abcdef0) runs build 6f5e4d3c2b1a. This kleya is 0a1b2c3d4e5f.
> From release v0.2.0 for aarch64-unknown-linux-gnu, 75.3 MiB to send:
>   kleyad            replace
>   kleya-spaced      replace on disk; Space 'work' keeps the earlier one until it is unmounted
>   kleya-enroll-aws  unchanged
>   kleya             replace
>   kleya-noded       replace
> Programs that Kleya runs on dev will end, also agents and shells.
> Update dev? [y/N]
> ```
>
> - The plan is written to stderr. The sentence on programs is there only if `kleyad` or `kleya-noded` is replaced.
> - The question defaults to no. `--yes` skips it. Without a terminal and without `--yes`, the command returns `ConfigInvalid` (2), as `kleya update` does.
> - `--dry-run` prints the plan on stdout and stops. It has read `blake3.sum` and downloaded no binary.
> - With `--json`, stdout has exactly one `NodeUpdatePlan` in a `CliEnvelope`. `--dry-run` prints it at once. Otherwise it is printed after the last replacement, and not at all if the command fails.
> - If nothing is to be replaced, the command says so, asks nothing and exits 0. A `kleya-noded` that still has to be restarted by hand makes that 74.
>
> ### Replacement
>
> After the question, `kleya` downloads every file that it will push into a temporary directory. The download uses the TLS client of [release verification](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1), and length and `BLAKE3` digest are checked. Only when it has all of them does the first push begin. The Node needs no internet access of its own, because everything comes from `kleya` over `kleya/core/1`.
>
> The order is fixed: `kleyad`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`, `kleya`, `kleya-noded`.
>
> 1. **`kleyad`** travels as `InstallCore`. Then `kleya` repeats `Park` every `CORE_UPDATE_POLL_SECONDS` (2) after each failed attempt, for at most `CORE_UPDATE_CONFIRM_SECONDS_MAX` (240) in all. `stale`, `io`, `no-answer` and an answer of another revision are retried, and any other error is reported. The first answer of the new revision ends the Node's probation. `ListBinaries` must then have the new digest for `kleyad`. If not, the Node has gone back to the previous one, which can have the same revision.
> 2. **`kleya-spaced`** travels as `InstallCapability` with `stage-only`, and the next three as `InstallProgram`. The Node runs each once to check its revision, and then renames it into place. No daemon is restarted.
> 3. **`kleya-noded`** comes last, as `InstallCapability` with `restart-unit`, or with `stage-only` if `kleyad` cannot restart it. The Node rolls it back if it does not register after a restart.
>
> Each replacement prints a line on stdout, such as `updated kleya-spaced on dev`. With `--json` these lines go to stderr.
>
> ### If it stops half way
>
> A push that the Node refuses, or one that fails, ends the command with `Io` (74). The message names what was replaced and what was not. Running the command again finishes the update, because it compares again and pushes only what differs.
>
> | Stopped | State of the Node | What works |
> |---|---|---|
> | Before the new `kleyad` is in place | As before | What worked before. A command to a Node of another build is refused as usual |
> | While `kleya` waits for the new `kleyad` | It goes back to the previous `kleyad` after `CORE_UPDATE_PROBATION_SECONDS` plus `CORE_UPDATE_STARTUP_GRACE_SECONDS` (150 in all), unless a command of its controller reaches it before | The same. Mounted Spaces go on |
> | After `kleyad`, before `kleya-noded` | `kleyad` is new. Each other binary is whole, and new or old | Mounted Spaces, and what needs `kleyad` only: `kleya status`, `kleya cap list --node`, `kleya space attach --node`, `kleya terminate`. Every command that starts a program or copies a file is refused with `RevisionMismatch` (74), which names `kleya node update`, and `kleya status` has the problem `revision` |
> | `kleya-noded` was rolled back | The same, with the old `kleya-noded` running | The same |
> | After `kleya-noded` | All new | Everything |
>
> SIGINT returns `UserAborted` (10). Before the first push nothing has changed. After it, stderr says what was replaced. A binary that has reached the Node whole is still installed there, and rolled back if necessary.
>
> **Going back.** `kleyad` and `kleya-noded` go back by themselves if they do not work. `kleya`, `kleya-spaced` and the plugins do not, because each has run once before it was put in place. There is no way back for the Node as a whole except the same command from an earlier `kleya`.
>
> **Two updates at once.** A second command compares by itself and can push a binary again that the first has just installed. The Node refuses a push while another replacement [can still roll back](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1). That ends the second command with 74 and leaves the first one alone. Both have the same build, because the local `kleyad` must have it too.
>
> ### Programs and Spaces during the update
>
> **Programs.** A new `kleyad` ends every session, and with it the programs of `connect`, `node exec`, `node harness` and `node apply`. What such a program left running in the background, such as a `tmux` server, ends when `kleya-noded` restarts. Until that, no new program can be started. This is the time in which the other binaries travel. The question therefore says that programs end, and names no number: a Node of another build cannot be asked for its sessions.
>
> **Spaces.** A mounted Space goes on, with its edits and its leases, because a running `kleya-spaced` keeps the file that it was started from. The new file is used when the daemon of the Space starts the next time: after an unmount and a new attach, after a restart of the Node, or if the daemon fails and systemd starts it again. `kleya node update` never unmounts a Space and never restarts its daemon, also not with `--yes`. At the end it names each daemon that runs another build, and exits 0:
>
> ```text
> Space 'work' on dev goes on with kleya-spaced of build 6f5e4d3c2b1a. To give it the new one, when no program uses it:
>   kleya node exec dev -- kleya space unmount work
>   then attach it again, with every --ws that it had: kleya space attach work --node dev --ws <WS>
> ```
>
> The plain `unmount` stores everything first, and fails without a loss if it cannot. A command contains only the name of a Space that this host has configured. Another one is named without a command. Until then the new `kleya` on the Node works with the earlier `kleya-spaced` as on any host after `kleya update`.
>
> ### Nodes that were enrolled by hand
>
> The same command serves every kind of Node. What differs comes from the answer to `ListBinaries`:
>
> - **Another directory.** `kleyad` replaces its own executable where that is, and the others in its `bin_dir`.
> - **No right to write.** `kleyad` says which binary it cannot replace and why. The command then changes nothing and exits 2. These binaries are replaced on that machine, by whoever installed them.
> - **No unit.** On macOS, in a container and wherever `kleya-noded` was started by hand, `kleyad` cannot restart it. The new file is put in place, and the command ends with `Io` (74): `kleya-noded on my-mac is replaced, but the earlier one still runs, and kleyad cannot restart it there. Restart it on that machine`. It is no success, because every program is refused until then. Repeating the command says the same until `kleya-noded` was restarted, and then exits 0.
> - **A machine that is also a workstation.** Its `kleya` and `kleya-node-aws` are updated too. They need one build to work together.
>
> ### Nodes from before this section
>
> The `kleyad` of an older Node knows neither its target nor `ListBinaries`. Its `Parked` has no `target`, and that is how `kleya` notices. Such a Node needs `--from DIR` once, also from a release, because `kleya` cannot know which file to download. Without it the command returns `ConfigInvalid` (2) and says so. `DIR` needs only `kleyad` for this. The plan and `--dry-run` have only `kleyad`, and say that the rest is compared once it runs. The question covers both. A `kleyad` for another processor is refused by the Node, which changes nothing.
>
> After the new `kleyad` has answered, the command prepares again, now with everything that the Node says, and goes on. If `DIR` lacks a file that is now needed, it returns `ConfigInvalid` (2) and names what is missing. The next `kleya node update` needs no `--from` then, unless `kleya` is a development build.

### `.specs/cli/specs/02-capability-lifecycle.md` → Local and remote lifecycle operations (Modify)

In item 2, on `kleya cap enable`. Current text:

> - With `--node`, pushes the binary from `bin_dir` via `CoreFrame::InstallCapability` when it is trusted and in the executable format of the Node's operating system, then sends `CoreFrame::EnableCapability`. Otherwise it only enables the capability, and says on stderr that no binary was pushed and why.

Becomes:

> - With `--node`, asks the Node with `ListBinaries` whether it has the binary, and pushes nothing if it has: [`kleya node update`](#updating-a-node) brings it to another build. If it is missing, the file comes from the same sources as there, `--from DIR` or the release, and is pushed via `CoreFrame::InstallCapability`. For a third-party capability it comes from `--from DIR` or `bin_dir`, and is always pushed. Without a suitable file the command returns `ConfigInvalid` (2) and sends nothing. Then it sends `CoreFrame::EnableCapability`.

Also in item 2. Current text:

> - **`kleya cap update [<cap>] [--node HANDLE]`** does the same for one capability or for every enabled one. Naming a third-party capability is `ConfigInvalid` (2). Without a name, third-party capabilities are skipped with a note on stderr. With `--node`, a missing, untrusted or unsuitable local binary of any of them is `ConfigInvalid` (2) and nothing is sent.

Becomes:

> - **`kleya cap update [<cap>]`** does the same on this host for one capability or for every enabled one. Naming a third-party capability is `ConfigInvalid` (2). Without a name, third-party capabilities are skipped with a note on stderr. It has no `--node`: a Node is updated as a whole.

### `.specs/cli/specs/02-capability-lifecycle.md` → Local and remote lifecycle operations (Remove)

Item 6, from the first line to the last. Current text of these two:

> 6. **`kleya node update HANDLE [--core-binary FILE] [--binary FILE]`** brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of this `kleya`.

> - Restarting `kleyad` ends open sessions on the Node. Mounted Spaces keep running.

### `.specs/cli/specs/02-capability-lifecycle.md` → Assumptions and open questions (Modify)

Four entries go: the Decisions *One command updates both Node daemons*, *Equal revisions are not pushed* and *Files, not downloads*, and the Open question that begins "Should `kleya node update` download the release archives". These Decisions take their place:

> - *One command for the whole Node.* **`kleya node update` replaces every release binary that is there.** They speak one protocol revision, and a Node with several builds fails in ways that nobody expects. `kleya cap update --node` did a part of it and is gone.
> - *Digests decide.* **Compare files, not versions or revisions.** Two builds from changed sources share a revision, and a developer wants the later one. The digest needs no program to run on the Node, and makes a repeated command cheap.
> - *The operator's machine downloads.* **Not the Node.** It has the client and the check already, `kleyad` stays free of both, and a Node without internet access is no special case. The price is one upload for each Node.
> - *Single files, not archives.* **Download `<binary>-<target>`.** Its digest is the one that the Node reports, so the plan needs no download. An archive would have to be fetched and unpacked first.
> - *No flag for each binary.* **One directory.** A developer builds the whole workspace into one, and `kleya` pushes only what differs.
> - *`kleya-noded` comes last.* **It closes the update.** As long as it is old, programs are refused and `kleya status` names the command, so an update that stopped cannot go unnoticed. The price is that no program starts while the other files travel.
> - *Spaces are not remounted.* **The command says how, and does nothing.** An unmount fails while a program uses the mount, and a new attach needs the grant that the operator chose. Only the operator knows when.
> - *A question.* **The update ends programs, so it asks.** An agent that has worked for an hour is worth one `y`.

### `.specs/core/specs/04-supervision-and-updates.md` → Rights to control units (Modify)

Current text:

> So enabling `nodes` on a launched Node succeeds, and with it `kleya cap update nodes --node`, which enables after every push.

Becomes:

> So enabling `nodes` on a launched Node succeeds.

Current text:

> through `kleya cap enable`, `kleya cap update` and `kleya cap disable` with `--node`.

Becomes:

> through `kleya cap enable` and `kleya cap disable` with `--node`.

### `.specs/core/specs/04-supervision-and-updates.md` → Atomic updates and capability push (Modify)

Current text:

> `CoreFrame::InstallCore` and `CoreFrame::InstallCapability` share one receiver.

Becomes:

> `CoreFrame::InstallCore`, `CoreFrame::InstallCapability` and `CoreFrame::InstallProgram` share one receiver.

Current text:

> All release archive downloads (

Becomes:

> All downloads of a release, the single files `<binary>-<target>` for [Nodes](#updating-a-node) and the archives (

### `.specs/core/specs/04-supervision-and-updates.md` → Atomic updates and capability push (Add)

Before "Receiving a pushed binary":

> - **What a Node has (`CoreFrame::ListBinaries`).** `Parked` names the target for which the `kleyad` of the Node was built. `ListBinaries` changes nothing and is answered with `Binaries`:
>   - `binaries` has one entry for each [release binary](../cli/specs/02-capability-lifecycle.md#release-binaries) that is there: the executable of the running `kleyad`, and the others in `bin_dir`. It has the name, and the `BLAKE3` digest of the file. `refusal` says why this `kleyad` could not replace it, or is `null`. A file that is not a trusted executable, or a directory in which `kleyad` cannot create a file, is a reason. A file that cannot be read has no digest and a `refusal`. A missing binary is not listed, and neither is one that no release has.
>   - `daemons` has capability, instance and revision of each registered daemon.
>   - `restarts_noded` says whether systemd knows `kleya-noded.service`. If it cannot be asked, that is `false`.

After "Pushing and updating capabilities":

> - **Checking a pushed release binary.** Before `kleyad` renames `kleya-noded`, `kleya-spaced` or a program of `InstallProgram` into place, it runs the staged file as it does for a new `kleyad`: with the single argument `revision`, an empty environment and the same limit. An answer other than the announced revision is refused with `io`, and nothing has changed. This finds a file of another build, for another processor, or one that needs a newer C library than the Node has. The binary of a third-party capability is not run.
> - **Other programs (`CoreFrame::InstallProgram { program, size, blake3, revision }`).** `program` is `kleya`, `kleya-node-aws` or `kleya-enroll-aws`. `kleyad` receives and checks the file, keeps the earlier one as `<program>.previous` and renames the new one into place. It restarts nothing. Programs that run already keep the earlier file. The rule of one replacement at a time holds here too.

### `.specs/core/specs/04-supervision-and-updates.md` → Assumptions and open questions (Modify)

Current text:

> - Which parts of the handshake and of `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated?

Becomes:

> - Which parts of the handshake, `Park`, `ListBinaries` and `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated? Everything after the new `kleyad` runs is between equal revisions.

### `.specs/core/specs/02-transport-and-alpn-router.md` → Inbound dial fairness and connection parking (Modify)

Current text:

> The option is valid only with `CoreFrame::Park` and `CoreFrame::InstallCore`, completes the same handshake,

Becomes:

> The option is valid only with `CoreFrame::Park`, `CoreFrame::ListBinaries` and `CoreFrame::InstallCore`, completes the same handshake,

Current text:

> While a controller sends the body of `InstallCore` or `InstallCapability`,

Becomes:

> While a controller sends the body of `InstallCore`, `InstallCapability` or `InstallProgram`,

In the Decisions. Current text:

> - *Mismatch admission limited to two frames.* **`Park` and `InstallCore` only.** The CLI needs the Node's revision and the ability to change it.

Becomes:

> - *Mismatch admission limited to three frames.* **`Park`, `ListBinaries` and `InstallCore` only.** The CLI needs the Node's revision, what is installed there, and the ability to change it.

### `.specs/core/specs/03-capability-bus-ipc.md` → Control framing and stream-claim protocol, Clients that leave (Modify)

Current text:

> revision mismatch admission for `Park` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`,

Becomes:

> revision mismatch admission for `Park`, `ListBinaries` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`, `Binaries`,

Current text:

> | `RemoteCoreRequest` with `Park` or `ListCapabilities` |

Becomes:

> | `RemoteCoreRequest` with `Park`, `ListCapabilities` or `ListBinaries` |

Current text:

> | `RemoteCoreRequest` with `InstallCore` or `InstallCapability` |

Becomes:

> | `RemoteCoreRequest` with `InstallCore`, `InstallCapability` or `InstallProgram` |

### `.specs/core/specs/01-identity-and-enrollment.md` → Revocation (Modify)

Current text:

> including an `InstallCapability` or `InstallCore` transfer

Becomes:

> including the transfer of a binary

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> kleya cap <list [--json] | enable <cap> | disable <cap> [--force] | update [<cap>]> [--node HANDLE]

Becomes:

> kleya cap <list [--json] | enable <cap> [--from DIR] | disable <cap> [--force]> [--node HANDLE]
> kleya cap update [<cap>]

`--from` needs `--node`. Below, current text:

> `kleya cap list|enable|disable|update [--node HANDLE]` manages local or remote Tier 1 capability binaries (`nodes`, `spaces`);

Becomes:

> `kleya cap list|enable|disable [--node HANDLE]` and `kleya cap update` manage local or remote Tier 1 capability binaries (`nodes`, `spaces`);

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

> - `kleya node update HANDLE [--core-binary FILE] [--binary FILE]` updates `kleyad`, waits up to four minutes for the Node to return on the new revision, then updates `kleya-noded`. See [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md).

Becomes:

> - `kleya node update HANDLE [--from DIR] [--dry-run] [--yes] [--json]` brings all of Kleya on a Node to the build of this `kleya`, after a plan and a question. The files come from the release of this `kleya`, or from `DIR`. `kleyad` is first, and the command waits up to four minutes for the Node to return with it. Mounted Spaces go on with their earlier `kleya-spaced`. See [Updating a Node](#updating-a-node).

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> and `kleya cap update --node` or `kleya node update` without a suitable local binary, return `ConfigInvalid` (2). An interrupt of `kleya update` before the first replacement, or of `kleya node update` while it waits for the Node, returns `UserAborted` (10).

Becomes:

> `kleya node update` or `kleya cap enable --node` without a suitable file for the Node, and a Node whose `kleyad` may not replace one of its binaries, return `ConfigInvalid` (2). A `kleya-noded` that is replaced and still has to be restarted by hand returns `Io` (74). An interrupt of `kleya update` before the first replacement, or of `kleya node update` at any time, returns `UserAborted` (10).

### `.specs/08-testing.md` → Regression coverage (Add)

After the items on pushed binaries:

> - Update a Node over a real paired loopback session, with a real `kleyad` and `kleya-noded` on each side and a `kleya-spaced` that has a Space. Stop the command after each replacement: what the Node refuses, what `kleya status` says and what a second run pushes must be as [specified](#updating-a-node). The Space keeps its daemon and its edits throughout.

---

## Type changes

[`core/specs/canonical-types.schema.json`](../core/specs/canonical-types.schema.json) gets two definitions:

```json
{
  "$comment": "Folds into the core canonical-types.schema.json. New: InstalledBinary, RunningDaemon.",
  "$defs": {
    "InstalledBinary": {
      "description": "One release binary on a Node.",
      "type": "object",
      "additionalProperties": false,
      "required": ["binary", "blake3", "refusal"],
      "properties": {
        "binary": {
          "enum": ["kleya", "kleyad", "kleya-noded", "kleya-spaced", "kleya-node-aws", "kleya-enroll-aws"]
        },
        "blake3": {
          "description": "Digest of the file, or null if it cannot be read.",
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "refusal": {
          "description": "Why kleyad could not replace the file, or null.",
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason" }
          ]
        }
      }
    },
    "RunningDaemon": {
      "description": "One daemon that is registered with a kleyad.",
      "type": "object",
      "additionalProperties": false,
      "required": ["capability", "instance", "revision"],
      "properties": {
        "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
        "instance": { "type": "string", "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$" },
        "revision": { "type": "string", "minLength": 1, "maxLength": 64 }
      }
    }
  }
}
```

In the same file:

- `CoreFrame` gets `list-binaries` without further fields.
- `CoreFrame` gets `binaries` with the required fields `binaries` (at most 6 `InstalledBinary`, each name once), `daemons` (`RunningDaemon`) and `restarts_noded` (a boolean).
- `CoreFrame` gets `install-program` with the required fields `program` (`kleya`, `kleya-node-aws` or `kleya-enroll-aws`) and `size`, `blake3` and `revision` as in `install-core`.
- `parked` gets the optional `target`, a string of 1 to 64 printable ASCII characters without spaces. Every `kleyad` with this change sends it.
- The description of `allow_revision_mismatch` in `RemoteCoreOptions` names `list-binaries` too.

[`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) gets `NodeUpdatePlan`, and the `data` of `CliEnvelope` accepts it:

```json
{
  "$comment": "Folds into the cli canonical-types.schema.json. New: NodeUpdatePlan, NodeBinaryEntry.",
  "$defs": {
    "NodeBinaryEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["binary", "action", "size", "blake3"],
      "properties": {
        "binary": {
          "enum": ["kleya", "kleyad", "kleya-noded", "kleya-spaced", "kleya-node-aws", "kleya-enroll-aws"]
        },
        "action": { "enum": ["replace", "stage-only", "unchanged"] },
        "size": { "description": "Bytes of the new file.", "type": "integer", "minimum": 1, "maximum": 268435456 },
        "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "NodeUpdatePlan": {
      "description": "Entries are in the order of the replacement. If target is null, the Node is older than ListBinaries and the only entry is kleyad.",
      "type": "object",
      "additionalProperties": false,
      "required": ["host_id", "target", "from_revision", "to_revision", "release", "entries", "earlier_daemons"],
      "properties": {
        "host_id": { "type": "string", "minLength": 1, "maxLength": 128 },
        "target": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "from_revision": { "description": "Revision that the kleyad of the Node announced at first.", "type": "string", "minLength": 1, "maxLength": 64 },
        "to_revision": { "type": "string", "minLength": 1, "maxLength": 64 },
        "release": { "description": "Version of the release, or null with --from.", "type": ["string", "null"], "minLength": 1 },
        "entries": { "type": "array", "minItems": 1, "maxItems": 6, "items": { "$ref": "#/$defs/NodeBinaryEntry" } },
        "earlier_daemons": {
          "description": "Daemons that go on with another build after the update.",
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/core-canonical-types.schema.json#/$defs/RunningDaemon" }
        }
      }
    }
  }
}
```

For a Node from before this change, the document that is printed at the end has the target and all entries, and `kleyad` in it is `replace`.

---

## Implementation notes

### What was looked at

- **The command today.** [`node_update.rs`](../../crates/kleya-cli/src/node_update.rs) has the order, the wait and the check of a file. `Payload::read` compares only the first four bytes with the system, not the processor. [`cap.rs`](../../crates/kleya-cli/src/cap.rs) pushes from `bin_dir` through the same type.
- **The release is ready for Linux.** Since v0.1.0-rc.9 at the latest, each release has `<binary>-<target>` for both Linux targets as assets on GitHub, listed in `blake3.sum`. `Source::download` in [`release.rs`](../../crates/kleya-cli/src/update/release.rs) fetches any asset with a digest of that list. For macOS there are only archives. The step "Stage raw Linux executables" in [`release.yml`](../../.github/workflows/release.yml) needs the third target, and the count of payload files changes from 33 to 39.
- **Is it a release?** `of_release` in [`first_boot.rs`](../../crates/kleya-cli/src/update/first_boot.rs) compares the commit of the tag with the own revision. The new command uses the same function.
- **The Node knows its target.** `TARGET_TRIPLE` in [`kleya-daemon`](../../crates/kleya-daemon/src/lib.rs) is set at build time.
- **Who may write.** On a launched Node, `/opt/kleya/bin` and the files in it belong to `ec2-user`, as which `kleyad` runs. `/usr/local/bin/kleya` is a link to the file there, so a rename is enough. `receive_binary` in [`push.rs`](../../crates/kleya-daemon/src/push.rs) and `install_binary` in [`supervision.rs`](../../crates/kleya-daemon/src/supervision.rs) do all that `InstallProgram` needs, and `check_revision` in [`update.rs`](../../crates/kleya-daemon/src/update.rs) is the check before the rename.
- **An unknown request ends the session.** `serve_core_session` closes it if it cannot decode a frame, and the controller cannot tell that from a lost connection. So `kleya` sends `ListBinaries` only after a `Parked` with a target.
- **Daemons that are listed.** A new `kleyad` knows a daemon only once that has registered again. So the list at the end of the command joins those that the Node named before and after the replacement.
- **`kleya-noded` on a Mac.** [`units.rs`](../../crates/kleya-daemon/src/units.rs) knows only `systemctl`. Today `kleya node update` for a Mac therefore replaces `kleya-noded`, cannot restart it, puts the earlier one back and fails.
- **Sizes.** For `aarch64-unknown-linux-gnu`, the files of v0.1.0-rc.9 have 17.2 (`kleyad`), 6.8 (`kleya-noded`), 20.8 (`kleya`), 30.5 (`kleya-spaced`) and 9.0 MiB (`kleya-enroll-aws`), 84 MiB in all. The four that follow `kleyad` take about 28 seconds at 20 Mbit/s, and in that time no program can be started.

### Pull requests

Each can be released by itself.

1. **The Node says what it has.** `target` in `Parked`, `ListBinaries`, `InstallProgram`, the argument `revision` of `kleya`, `kleya-node-aws` and `kleya-enroll-aws`, and the check before the rename. No command uses the new frames yet. It should be in a release before the others, because Nodes launched with it need no `--from` later.
2. **`kleya node update` replaces everything.** The new section, with `--from`, the plan, the question, `--dry-run` and `--json`. `--core-binary` and `--binary` go. Until pull request 3, the files without `--from` come from `bin_dir`, with the checks of today and that of the processor, and the message for a Mac names `--from`.
3. **Files from the release.** The download, the third target in `release.yml`, and the end of `bin_dir` as a source. From here on a Mac updates a Linux Node without an option.
4. **`kleya cap` with `--node`.** `enable` installs what is missing from the same sources, and `update` loses `--node`.

The changelog of pull request 2 says that scripts now need `--yes`, and what replaces the two options. That of pull request 4 names `kleya node update` for `kleya cap update --node`.

### Tests

With real `kleyad`, `kleya-noded` and `kleya-spaced` on loopback. Units and releases are fakes where nothing else is possible: a unit controller that starts and ends real processes, and a local release server as in the tests of `kleya update`.

- Each combination of a binary that is missing, equal and different on the Node. A second run right after a success pushes nothing and asks nothing.
- The command ends after each step: by SIGINT, by a refusal, and by a killed local `kleyad`. For each, compare the table in the spec with the Node, and finish with a second run.
- A new `kleyad` with the same revision and another digest. It is pushed, and one that goes back to the earlier file is reported as a failure although the revision is right.
- A `kleya-spaced`, `kleya` and `kleya-noded` of another revision, for another processor, or that do not start: refused before the rename, and the file on the Node is unchanged.
- A Space with an open file and edits that are not flushed: same process before and after, the edits arrive in the bucket, and the message names the Space. After an unmount and an attach, its daemon has the new revision. A Space that this host has not configured is named without a command.
- `kleya-noded` without a unit: file replaced, process untouched, exit `74`, the same for a second run, and `0` after a restart.
- A directory that `kleyad` cannot write to, a binary that is a link, and one that others can write to: exit `2`, and nothing was pushed. A `kleyad` whose own directory is not `bin_dir`.
- An older Node, whose `Parked` has no target: without `--from`, with a `DIR` that has only `kleyad`, with all files, and with a `kleyad` for another processor. `ListBinaries` is never sent to it.
- Two commands at once, with a pause at each step of the first. Whatever the order, each file on the Node is whole at every moment, and a last run finds nothing to do.
- A development build without `--from`; a release that lacks a file, has another digest or cannot be reached; a connection that breaks during the download. Nothing was pushed in any of them.
- No terminal and no `--yes`; an answer other than `y`; `--dry-run`, which downloads no binary; `--json` with exactly one document on stdout, and none after a failure.
- `kleya cap enable spaces --node`: with the binary there, with it missing, and for a third-party capability.
- Text from the Node, such as a `refusal`, is escaped and bounded in every message. An answer to `ListBinaries` with a name twice, an unknown name or seven entries is refused.

Only a real Node shows the following. It is checked once by hand before pull requests 2 and 3 are merged, and added to [`docs/e2e-aws.md`](../../docs/e2e-aws.md):

- From a Mac to a launched Node with Amazon Linux 2023, arm64 and x86_64: the restart through the sudo rule, `kleyad-restore`, and the C library of the image.
- A mounted Space, on which a build runs in a `tmux` session, across the update.
- A Mac as a Node, with `kleyad` and `kleya-noded` started by hand, and once run by launchd.
- The time in which no program can be started, on a usual connection of an operator.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Remove item 6 of "Local and remote lifecycle operations", and let the last bullet of item 5 there link to the new section.
3. Fold the Type changes into the two schemas.
4. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

Overlaps with other change specs. None has to come first:

- **[Notice hosts of a Space with an older Kleya](2026-12-30-space_versions.md)** prints `kleya cap update spaces --node <node>` for an outdated Space on a Node, in the block on `outdated` and in the errors that name both builds. With pull request 4 this becomes `kleya node update <node>`. The rest of its three commands stays. That spec also records the decision of the owner that led to this one. Whichever is merged second changes the text and the code. How hosts of different builds treat each other is settled there and not here.
- **[Let agents go on without the caller](2026-12-26-node_agent_jobs.md)** quotes "Restarting `kleyad` ends open sessions on the Node. Mounted Spaces keep running." and adds that tasks go on. If this change is merged first, that sentence belongs in "Programs and Spaces during the update", and the question names only programs that are no tasks. Its supervisor is the file of `kleya-noded`, which a running task keeps.
- **[Keep a lack of memory inside one session](2026-12-26-node_session_limits.md)** asks whether `kleya node update` should bring units too. See the open question below.
- **[Say what a launch waits for](2026-12-26-launch_progress.md)** and **[See the state of all Nodes at once](2026-12-26-node_health.md)** name `kleya node update` in messages that stay right. Both use `Park`, whose answer only gets a field.
- **[Shared cache of compiled results](2026-12-26-spaces_cache.md)** and **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** say that a Node keeps the `kleya` of its launch. After pull request 2 an update is enough. So does the guide in **[AWS resource setup](2026-12-26-aws_resource_setup.md)**, on launching development builds.
- **[More AWS compute backends](2026-12-26-aws_compute_backends.md)** runs units without systemd. `restarts_noded` is then `true` if its supervisor has the unit. Its copy of `kleyad` that belongs to root is not updated, as that spec says.
- **The open proposal for a choice of harnesses and tools on Nodes** (pull request 175) makes the first boot smaller and adds `kleya node install`. It installs the same Kleya binaries in the same directory, so nothing here changes. That command brings tools of others, and this one Kleya.

---

## Assumptions and open questions

**Assumptions**

- A running program keeps the file that it was started from after a rename, on Linux and macOS.
- A `kleya-spaced` can open a local store that the one before it left, or refuses without changing it. This is needed today as well, after `kleya cap update spaces` and a restart.
- The machine of the operator reaches the release server, or the operator has the files in a directory.

**Decisions**

- *No compatibility with the options of today.* **`--core-binary`, `--binary` and `kleya cap update --node` go.** Kleya has no release yet that must be supported for long.
- *An older Node needs `--from` once.* **Not a guess at its processor.** The kind of a Node says that it runs Linux, but not on what. Trying both files would work, and be code for a single update of Nodes that live for days.
- *Both frames, `InstallCapability` and `InstallProgram`.* **No common one.** The first restarts a unit and is also for capabilities of third parties. The second does neither.
- *All six release binaries.* **Also `kleya-node-aws`, if it is there.** A machine that is a Node and a workstation would otherwise have a new `kleya` and an old plugin, which refuse each other.
- *Nothing is installed that was not there.* **An update adds no capability.** `kleya-spaced` on a Node also needs a unit and `nfs-utils`, and `kleya cap enable spaces --node` is the wish for it.
- *A `kleya-noded` that has to be restarted by hand is a failure.* **Exit `74`.** Programs are refused until then, and a script must not go on. A Space with the earlier `kleya-spaced` works, and so exits `0`.
- *Downloads are not kept.* **A temporary directory.** A repeated command needs only what still differs.

**Open questions**

- *Should there be an option that remounts Spaces?* It would unmount each Space of the Node, stop if that fails, and attach it again with a new grant. For this `kleya` has to know the options of the last attach, and may not take them from the Node, whose answer is only a claim. *Recommendation:* not in this change. The two commands are printed, and an operator who has to run them often will say so.
- *Should one command update all paired Nodes?* Pushing is the smaller part. It has to be settled what happens with Nodes that do not answer or have ended, whether one question is enough for all, and what the exit code says if some fail. *Recommendation:* not in this change. A loop in the shell with `--yes` does it, and `kleya status` shows which Nodes are left. If it comes, it should follow the rules of [`kleya terminate --ended`](2026-12-30-ended_nodes.md).
- *Should the update also bring systemd units, the sudo rule and the restore scripts?* They are written at the first boot and belong to root, and `kleyad` may not write them. *Recommendation:* no. A change that needs a new unit says so in the changelog, and the Node is launched again. A second right as root on each Node is too much for this.
- *Should binaries travel compressed?* The archives of a release have less than a third of the size of the files. *Recommendation:* measure first, with the last check on a real Node. `kleya/node/1` has zstd already, and the receiver of `kleyad` would need a limit on the unpacked size.

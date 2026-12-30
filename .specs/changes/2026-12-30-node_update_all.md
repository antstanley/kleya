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
| [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md) | New section "Updating a Node"; `kleya cap update` loses `--node`; the `revision` argument of all binaries |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | `ListBinaries`, `InstallProgram`, the check of a pushed binary before it is used |
| [`core/specs/02-transport-and-alpn-router.md`](../core/specs/02-transport-and-alpn-router.md) | `ListBinaries` is admitted for a Node of another revision; a longer limit for a push |
| [`core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md) | The new frames, their validation, and what becomes of them when the client goes away |
| [`core/specs/01-identity-and-enrollment.md`](../core/specs/01-identity-and-enrollment.md) | `InstallProgram` in the table on revocation |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya cap update` leaves the row of the remote commands |
| [`02-cli-surface.md`](../02-cli-surface.md) | The two commands, and `KLEYA_UPDATE_API_URL` |
| [`07-error-model.md`](../07-error-model.md) | Exit codes of `kleya node update` |
| [`08-testing.md`](../08-testing.md) | The tests |
| [`core/specs/canonical-types.schema.json`](../core/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/getting-started.md`](../../docs/getting-started.md#6-update-kleya), [`docs/nodes.md`](../../docs/nodes.md#updating-revoking-and-terminating-nodes) (also the guide to development builds), [`docs/capabilities.md`](../../docs/capabilities.md), [`docs/cli-reference.md`](../../docs/cli-reference.md#kleya-node-update) (both commands and the exit codes), [`docs/configuration.md`](../../docs/configuration.md) (`KLEYA_UPDATE_API_URL`), [`docs/networking.md`](../../docs/networking.md) (what a Node accepts), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/credentials.md`](../../docs/credentials.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/cli/specs/02-capability-lifecycle.md` → Release binaries (Add)

After the item on `--version`:

> - Every release binary also answers the single argument `revision` with its build revision and exits 0. A Node uses this to check a pushed binary [before it is used](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1).
> - For both Linux targets, a release also publishes each binary as a file of its own, `<binary>-<target>`, with its digests in `blake3.sum` and `SHA256SUMS`. The [first boot](../cli/specs/02-capability-lifecycle.md#first-boot-digests) and [`kleya node update`](#updating-a-node) use these files.

### `.specs/cli/specs/02-capability-lifecycle.md` → Updating a Node (Add)

A new section after "Local and remote lifecycle operations". It replaces item 6 of that section, which is [removed](#specsclispecs02-capability-lifecyclemd--local-and-remote-lifecycle-operations-remove).

> ## Updating a Node
>
> ```text
> kleya node update HANDLE [--from DIR] [--dry-run] [--yes]
> ```
>
> The command brings the release binaries that a paired Node has to the build of this `kleya`. It works whatever revision the Node runs and needs no override. It installs nothing that the Node does not have.
>
> ### Preparation
>
> 1. **This host.** The binding must be `paired`, otherwise `ConfigInvalid` (2). The local `kleyad` must run the revision of `kleya`, otherwise `Io` (74), which names `kleya daemon stop`.
> 2. **The Node.** `Park` returns its revision and its target. `ListBinaries` returns the digest of each release binary there, why `kleyad` could not replace one, the daemons that run and their builds, and the free space.
> 3. **The files.** Each comes from the first of these places that has it:
>
>    | Place | What is used |
>    |---|---|
>    | `DIR`, with `--from DIR` | `DIR/<binary>`, such as the output directory of `cargo build`. It must be a regular file of 1 to 268,435,456 bytes in the executable format of the Node's system and, if the target is known, for its processor. A script that begins with `#!` is accepted too, for tests. A `DIR` without any release binary is `ConfigInvalid` (2) |
>    | The release of this `kleya` | The asset `<binary>-<target>`, whose digest is in `blake3.sum`. The release is found as for the [first boot](../cli/specs/02-capability-lifecycle.md#first-boot-digests): it is `v<its own version>`, if its commit is that of this `kleya` |
>
>    A development build has no release, so every file has to be in `DIR`. A file that neither place has is `ConfigInvalid` (2), and the message names the target of the Node and `--from`. A release that cannot be read is `Io` (74). It is not asked for if `DIR` has everything. `bin_dir` and `[providers.<name>.artifacts]` are never used.
> 4. **The plan.** A binary is `unchanged` if the file on the Node has the digest of the new one. For `kleyad` and `kleya-noded`, the running daemon must also have the revision of this `kleya`. Otherwise the binary is replaced, which restarts these two.
>
> Everything that can be refused is refused here, before the first push, with all binaries that it concerns in one message. Two more reasons are `ConfigInvalid` (2): `kleyad` could not replace a binary that differs, or the Node has less free space than the files need.
>
> **What the answer of a Node can do.** It is only a claim. The target must be one for which the release has files, and a binary one of the six names. `kleya` opens no path or address and runs no command that a Node has sent, and it shows text of the Node [escaped](../design-guidelines.md#text-from-other-hosts). So a Node that lies can keep itself from being updated, and nothing more.
>
> ### Plan and question
>
> ```text
> $ kleya node update dev
> dev (i-0123456789abcdef0) runs build 6f5e4d3c2b1a. This kleya is 0a1b2c3d4e5f.
> From release v0.2.0 for aarch64-unknown-linux-gnu, 84.3 MiB to send:
>   kleyad            replace
>   kleya-spaced      replace; Space 'work' goes on with the earlier one until it is unmounted
>   kleya-enroll-aws  replace
>   kleya             replace
>   kleya-noded       replace
> Programs that Kleya runs on dev will end, also agents and shells.
> Update dev? [y/N]
> ```
>
> - The plan is written to stderr. The sentence on programs is there only if `kleyad` or `kleya-noded` is replaced.
> - The question defaults to no, and declining it returns `UserAborted` (10). `--yes` skips it. Without a terminal and without `--yes`, the command returns `ConfigInvalid` (2), as `kleya update` does.
> - `--dry-run` prints the plan on stdout and stops. It has read `blake3.sum` and downloaded no binary.
> - If nothing is to be replaced, the command says so, asks nothing and exits 0.
>
> ### Replacement
>
> After the question, `kleya` downloads every file that it needs into a private temporary directory. The download uses the TLS client of [release verification](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1), and length and `BLAKE3` digest are checked. Only when it has all of them does the first push begin. Each push announces the digest from `blake3.sum`, or that of the file in `DIR`, and the Node checks what arrives against it. The Node needs no internet access of its own, because everything comes from `kleya` over `kleya/core/1`.
>
> The order is fixed: `kleyad`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`, `kleya`, `kleya-noded`.
>
> 1. **`kleyad`** travels as `InstallCore`. After that is accepted or fails with `stale`, `kleya` repeats `Park` every `CORE_UPDATE_POLL_SECONDS` (2) after each failed attempt, for at most `CORE_UPDATE_CONFIRM_SECONDS_MAX` (240) in all. `stale`, `io`, `no-answer` and an answer of another revision are retried, and any other error is reported. The first answer of the new revision ends the Node's probation. `ListBinaries` must then have the new digest for `kleyad`. If not, the Node runs the previous one, which can have the same revision, and the command fails with `Io` (74).
> 2. **`kleya-spaced`** travels as `InstallCapability` with `stage-only`, and the next three as `InstallProgram`. The Node runs each once to check its revision, and then renames it into place. No daemon is restarted.
> 3. **`kleya-noded`** comes last, as `InstallCapability` with `restart-unit`. The Node checks it in the same way, and rolls it back if it does not register after the restart.
>
> Each replacement prints a line on stdout, such as `updated kleya-spaced on dev`.
>
> ### If it stops half way
>
> A push that the Node refuses, or one that fails, ends the command with `Io` (74). The message names what was replaced and what was not. Running the command again finishes the update, because it compares again and pushes only what differs. The same holds after a loss of power on either side: each file on the Node is flushed to the disk before it is renamed.
>
> | Stopped | State of the Node | What works |
> |---|---|---|
> | Before the new `kleyad` is in place | As before | What worked before. A command to a Node of another build is refused as usual |
> | While `kleya` waits for the new `kleyad` | It goes back to the previous `kleyad` after `CORE_UPDATE_PROBATION_SECONDS` plus `CORE_UPDATE_STARTUP_GRACE_SECONDS` (150 in all), or at once if the Node restarts, unless `kleya` completes a handshake with it before, which `kleya status` does too | The same. Mounted Spaces go on |
> | After `kleyad`, before `kleya-noded` | `kleyad` is new. Each other binary is whole, and new or old | Mounted Spaces, and what needs `kleyad` only: `kleya status`, `kleya cap list --node`, `kleya terminate`. A Space can be attached as soon as `kleya-spaced` is new too. Every command that starts a program or copies a file is refused with `RevisionMismatch` (74), which names `kleya node update`, and `kleya status` has the problem `revision` |
> | `kleya-noded` was rolled back | The same, with the old `kleya-noded` running | The same |
> | After `kleya-noded` | All new | Everything |
>
> SIGINT returns `UserAborted` (10). Before the first push nothing has changed. After it, stderr says what was replaced. A binary that has reached the Node whole is still installed there, and rolled back if necessary.
>
> **Going back.** `kleyad` and `kleya-noded` go back by themselves if they do not work. `kleya`, `kleya-spaced` and the plugins do not, because each has run once before it was put in place. The Node as a whole goes back with the same command from an earlier `kleya`.
>
> **Two updates at once.** The Node refuses a push while another replacement [can still roll back](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1). A second command that has looked at the Node before the first one changed it can also push `kleyad` again, and the restart then ends the transfer of the first. In either case one command ends with 74, every file on the Node is whole, and running the command again finishes the update.
>
> ### Programs and Spaces during the update
>
> **Programs.** A new `kleyad` ends every session, and with it the programs of `connect`, `node exec`, `node harness` and `node apply`. What such a program left running in the background, such as a `tmux` server, ends when `kleya-noded` restarts. Until that, no new program can be started. This is the time in which the other binaries travel. The question therefore says that programs end, and names no number: a Node of another build cannot be asked for its sessions.
>
> **Spaces.** A mounted Space goes on, with its edits and its leases, because a running `kleya-spaced` keeps the file that it was started from. The new file is used when the daemon of the Space starts the next time: after an unmount and a new attach, after a restart of the Node, or if the daemon fails and systemd starts it again. In the last two cases its edits wait in the local store until the Space is attached again, as after any such end. `kleya node update` never unmounts a Space and never restarts its daemon, also not with `--yes`. At the end, also if nothing was to be replaced, it asks `ListBinaries` again, names each daemon of a Space that runs another build, and exits 0:
>
> ```text
> Space 'work' on dev goes on with kleya-spaced of build 6f5e4d3c2b1a. To give it the new one, when no program uses it:
>   kleya node exec dev -- kleya space unmount work
>   then attach it again with the same options as before: kleya space attach work --node dev --ws <WS>
> ```
>
> The plain `unmount` stores everything first, and fails without a loss if it cannot. A command contains only the name of a Space that this host has configured. Another one is named without a command. Until then the new `kleya` on the Node works with the earlier `kleya-spaced` as on any host after `kleya update`.
>
> ### Nodes that are updated on their own machine
>
> A Mac, a container, and a Linux machine on which `kleya-noded` was started by hand have no systemd unit that `kleyad` could restart. The same is true of a machine whose binaries belong to root. `kleyad` [says so](../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1), and the command changes nothing and exits 2. The message says to run `kleya update` on that machine, or to copy the binaries there for a development build, and then to restart `kleyad` and `kleya-noded` there.
>
> Every other machine that was enrolled by hand is updated like a launched Node, also its `kleya` and `kleya-node-aws` if it is a workstation too. `kleyad` replaces its own executable where that is, and the others in its `bin_dir`.
>
> ### Nodes from before this section
>
> The `kleyad` of an older Node knows neither its target nor `ListBinaries`. Its `Parked` has no `target`, and that is how `kleya` notices. Such a Node needs `--from DIR` with a `kleyad` once, because `kleya` cannot know which file to download. Without it the command returns `ConfigInvalid` (2), and says that the unpacked archive `kleya-daemon-<target>.tar.xz` of the release is such a directory:
>
> ```text
> kleya node update dev --from kleya-daemon-aarch64-unknown-linux-gnu
> ```
>
> The plan and `--dry-run` have only `kleyad`, and say that the rest is compared once it runs. The question covers both. A `kleyad` for another processor is refused by the Node, which changes nothing. After the new `kleyad` has answered, the command prepares again with everything that the Node says now, and goes on, with the other files from the release. If the second preparation is refused, `kleyad` is replaced already, and the message says so.

### `.specs/cli/specs/02-capability-lifecycle.md` → Local and remote lifecycle operations (Modify)

In item 2. Current text:

> - **`kleya cap update [<cap>] [--node HANDLE]`** does the same for one capability or for every enabled one. Naming a third-party capability is `ConfigInvalid` (2). Without a name, third-party capabilities are skipped with a note on stderr. With `--node`, a missing, untrusted or unsuitable local binary of any of them is `ConfigInvalid` (2) and nothing is sent.

Becomes:

> - **`kleya cap update [<cap>]`** does the same on this host for one capability or for every enabled one. Naming a third-party capability is `ConfigInvalid` (2). Without a name, third-party capabilities are skipped with a note on stderr. It has no `--node`: a Node is [updated as a whole](#updating-a-node).

### `.specs/cli/specs/02-capability-lifecycle.md` → Local and remote lifecycle operations (Remove)

Item 6, from the first line to the last. Current text of these two:

> 6. **`kleya node update HANDLE [--core-binary FILE] [--binary FILE]`** brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of this `kleya`.

> - Restarting `kleyad` ends open sessions on the Node. Mounted Spaces keep running.

### `.specs/cli/specs/02-capability-lifecycle.md` → Assumptions and open questions (Modify)

Four entries go: the Decisions *One command updates both Node daemons*, *Equal revisions are not pushed* and *Files, not downloads*, and the Open question that begins "Should `kleya node update` download the release archives". These Decisions take their place:

> - *One command for the whole Node.* **`kleya node update` replaces every release binary that is there.** They speak one protocol revision, and a Node with several builds fails in ways that nobody expects.
> - *Digests decide.* **Compare files, not versions or revisions.** Two builds from changed sources share a revision, and a developer wants the later one. The digest needs no program to run on the Node, and makes a repeated command cheap.
> - *The operator's machine downloads.* **Not the Node.** It has the client and the check already, `kleyad` stays free of both, and a Node without internet access is no special case. The price is one upload for each Node.
> - *Single files, not archives.* **Download `<binary>-<target>`.** Its digest is the one that the Node reports, so the plan needs no download. An archive would have to be fetched and unpacked first.
> - *No flag for each binary.* **One directory, and the release for what it lacks.** A developer builds the whole workspace into one. Both sources have the same commit, which the Node checks.
> - *`kleya-noded` comes last.* **It closes the update.** As long as it is old, programs are refused and `kleya status` names the command, so an update that stopped cannot go unnoticed. The price is that no program starts while the other files travel.
> - *No restart by hand.* **A Node whose `kleya-noded` cannot be restarted by `kleyad` is not touched.** A file that is replaced while the old daemon runs would leave a Node that refuses every program until somebody goes there. Who goes there can run `kleya update` as well.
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
>   - `binaries` has one entry for each [release binary](../cli/specs/02-capability-lifecycle.md#release-binaries) that is there: the executable of the running `kleyad`, and the others in `bin_dir`. It has the name, and the `BLAKE3` digest of the file. `refusal` says why this `kleyad` could not replace it, or is `null`. A reason is a file that is not a trusted executable or has more than `CAPABILITY_BINARY_BYTES_MAX` bytes, a directory in which `kleyad` cannot create a file, and for `kleya-noded` that systemd does not know `kleya-noded.service` or does not answer. A file that cannot be read, or that is too large, has no digest. A missing binary is not listed, and neither is one that no release has.
>   - `daemons` has capability, instance and revision of each registered daemon.
>   - `free_bytes` is the space that `kleyad` can still use in the directory of its executable or in `bin_dir`, whichever is less.

After "Pushing and updating capabilities":

> - **Checking a pushed release binary.** Before `kleyad` renames `kleya-noded`, `kleya-spaced` or a program of `InstallProgram` into place, it runs the staged file as it does for a new `kleyad`: with the single argument `revision`, an empty environment and the same limit. An answer other than the announced revision is refused with `io`, and nothing has changed. This finds a file of another build, for another processor, or one that needs a newer C library than the Node has. The file runs as the user of `kleyad`. The binary of a third-party capability is not run.
> - **Other programs (`CoreFrame::InstallProgram { program, size, blake3, revision }`).** `program` is `kleya`, `kleya-node-aws` or `kleya-enroll-aws`. `kleyad` receives and checks the file and renames it over the earlier one, of which it keeps no copy. It restarts nothing. Programs that run already keep the earlier file. The rule of one replacement at a time holds here too.

### `.specs/core/specs/04-supervision-and-updates.md` → Assumptions and open questions (Modify)

Current text:

> - Which parts of the handshake and of `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated?

Becomes:

> - Which parts of the handshake and of `Park`, `ListBinaries` and `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated? Everything after the new `kleyad` runs is between equal revisions.

### `.specs/core/specs/02-transport-and-alpn-router.md` → Inbound dial fairness and connection parking (Modify)

Current text:

> The option is valid only with `CoreFrame::Park` and `CoreFrame::InstallCore`, completes the same handshake,

Becomes:

> The option is valid only with `CoreFrame::Park`, `CoreFrame::ListBinaries` and `CoreFrame::InstallCore`, completes the same handshake,

Current text:

> While a controller sends the body of `InstallCore` or `InstallCapability`,

Becomes:

> While a controller sends the body of `InstallCore`, `InstallCapability` or `InstallProgram`,

Current text:

> A controller waits up to `BINARY_PUSH_EXCHANGE_SECONDS_MAX` (1,020) for a push in all,

Becomes:

> A controller waits up to `BINARY_PUSH_EXCHANGE_SECONDS_MAX` (1,080) for a push in all,

In the Decisions. Current text:

> - *Mismatch admission limited to two frames.* **`Park` and `InstallCore` only.** The CLI needs the Node's revision and the ability to change it.

Becomes:

> - *Mismatch admission limited to three frames.* **`Park`, `ListBinaries` and `InstallCore` only.** The CLI needs the Node's revision, what is installed there, and the ability to change it.

### `.specs/core/specs/03-capability-bus-ipc.md` → Control framing and stream-claim protocol, Clients that leave (Modify)

Current text:

> revision mismatch admission for `Park` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`,

Becomes:

> revision mismatch admission for `Park`, `ListBinaries` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`, `Binaries`,

In "Response validation". Current text:

> A `BusResponse::Error` without a reason is accepted, because its code already says what failed.

Becomes:

> In `CoreFrame::Binaries`, each release binary is named at most once, a `refusal` follows the rule for a reason, and each daemon needs a valid instance and revision. A `BusResponse::Error` without a reason is accepted, because its code already says what failed.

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

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Capabilities (remote)** | `kleya cap ... --node HANDLE` |

Becomes:

> | **Capabilities (remote)** | `kleya cap list\|enable\|disable --node HANDLE` |

### `.specs/02-cli-surface.md` → Capability and update environment variables (Modify)

Current text:

> | `KLEYA_UPDATE_API_URL` | `kleya update`, `kleya cap`, `kleya node provider`, `kleya launch` |

Becomes:

> | `KLEYA_UPDATE_API_URL` | `kleya update`, `kleya cap`, `kleya node provider`, `kleya node update`, `kleya launch` |

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> kleya cap <list [--json] | enable <cap> | disable <cap> [--force] | update [<cap>]> [--node HANDLE]

Becomes:

> kleya cap <list [--json] | enable <cap> | disable <cap> [--force]> [--node HANDLE]
> kleya cap update [<cap>]

Below, current text:

> `kleya cap` lists, installs, enables, disables, or updates Tier 1 capability binaries locally or on a paired Node.

Becomes:

> `kleya cap` lists, installs, enables or disables Tier 1 capability binaries locally or on a paired Node, and updates them locally.

Current text:

> `kleya cap list|enable|disable|update [--node HANDLE]` manages local or remote Tier 1 capability binaries (`nodes`, `spaces`);

Becomes:

> `kleya cap list|enable|disable [--node HANDLE]` manages local or remote Tier 1 capability binaries (`nodes`, `spaces`), and `kleya cap update` local ones;

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

> - `kleya node update HANDLE [--core-binary FILE] [--binary FILE]` updates `kleyad`, waits up to four minutes for the Node to return on the new revision, then updates `kleya-noded`. See [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md).

Becomes:

> - `kleya node update HANDLE [--from DIR] [--dry-run] [--yes]` brings all of Kleya on a Node to the build of this `kleya`, after a plan and a question. The files come from the release of this `kleya`, or from `DIR`. `kleyad` is first, and the command waits up to four minutes for the Node to return with it. Mounted Spaces go on with their earlier `kleya-spaced`. See [Updating a Node](#updating-a-node).

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> and `kleya cap update --node` or `kleya node update` without a suitable local binary, return `ConfigInvalid` (2). An interrupt of `kleya update` before the first replacement, or of `kleya node update` while it waits for the Node, returns `UserAborted` (10).

Becomes:

> and `kleya node update` without a suitable file for the Node, without enough space there, or for a Node whose `kleyad` cannot replace one of its binaries, return `ConfigInvalid` (2). An interrupt of `kleya update` before the first replacement, or of `kleya node update` at any time, returns `UserAborted` (10).

### `.specs/08-testing.md` → Regression coverage (Modify)

Current text:

> - Enable and update `spaces` on a Node whose `kleyad` may change no unit. Both must succeed once `kleya-spaced` is in place, and fail without it.

Becomes:

> - Enable `spaces` on a Node whose `kleyad` may change no unit. It must succeed once `kleya-spaced` is in place, and fail without it.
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
          "description": "Digest of the file, or null if it cannot be read or is too large.",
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
- `CoreFrame` gets `binaries` with the required fields `binaries` (at most 6 `InstalledBinary`, each name once), `daemons` (`RunningDaemon`) and `free_bytes` (an integer, at least 0).
- `CoreFrame` gets `install-program` with the required fields `program` (`kleya`, `kleya-node-aws` or `kleya-enroll-aws`) and `size`, `blake3` and `revision` as in `install-core`.
- `parked` gets the optional `target`, a string of 1 to 64 printable ASCII characters without spaces. Every `kleyad` with this change sends it.
- The description of `allow_revision_mismatch` in `RemoteCoreOptions` names `list-binaries` too.

---

## Implementation notes

### What was looked at

- **The command today.** [`node_update.rs`](../../crates/kleya-cli/src/node_update.rs) has the order, the wait and the check of a file. `Payload::read` compares only the first four bytes with the system, not the processor, and accepts a script. [`cap.rs`](../../crates/kleya-cli/src/cap.rs) pushes from `bin_dir` through the same type.
- **The release is ready.** v0.1.0-rc.9 has all six `<binary>-<target>` for both Linux targets as assets on GitHub, listed in `blake3.sum`. `Source::download` in [`release.rs`](../../crates/kleya-cli/src/update/release.rs) fetches any asset with a digest of that list. For macOS there are only archives, which is enough, because a Mac is updated on its own machine.
- **Is it a release?** `of_release` in [`first_boot.rs`](../../crates/kleya-cli/src/update/first_boot.rs) compares the commit of the tag with the own revision. The new command uses the same comparison.
- **The Node knows its target.** `TARGET_TRIPLE` in [`kleya-daemon`](../../crates/kleya-daemon/src/lib.rs) is set at build time.
- **Who may write.** On a launched Node, `/opt/kleya/bin` and the files in it belong to `ec2-user`, as which `kleyad` and all programs run. `/usr/local/bin/kleya` is a link to the file there, so a rename is enough. Programs of that user can change these files with or without this command, so it opens no new way. `receive_binary` in [`push.rs`](../../crates/kleya-daemon/src/push.rs) and `claim_replacement` in [`supervision.rs`](../../crates/kleya-daemon/src/supervision.rs) do most of what `InstallProgram` needs, and `check_revision` in [`update.rs`](../../crates/kleya-daemon/src/update.rs) is the check before the rename.
- **The check comes before the claim.** `kleyad` runs the staged file before it takes the one permit for replacements, so another push is still refused for at most 83 seconds. The new step makes a push longer all the same: its parts add up to 1,033 seconds, and an assertion at compile time wants `BINARY_PUSH_EXCHANGE_SECONDS_MAX` above that. It goes from 1,020 to 1,080.
- **`revision` is missing in three binaries.** `kleyad`, `kleya-noded` and `kleya-spaced` have it. `kleya` gets it as a hidden command. `kleya-node-aws` and `kleya-enroll-aws` need the `build.rs` of the others for it. The smoke test in [`release.yml`](../../.github/workflows/release.yml) asks all six.
- **Reading 84 MiB.** `kleyad` has one thread, so the digests are made on another one, and within the 60 seconds of a request. The space comes from `statvfs`, as in [`health.rs`](../../crates/node-core/src/health.rs).
- **An unknown request ends the session.** `serve_core_session` closes it if it cannot decode a frame, and the controller cannot tell that from a lost connection. So `kleya` sends `ListBinaries` only after a `Parked` with a target. The other way round, an earlier `kleya` reads a `Parked` with a target: `serde` passes over fields of a variant without any, also with `deny_unknown_fields`.
- **Daemons that are listed.** A new `kleyad` knows a daemon only once that has registered again, which takes up to about two seconds. So the list at the end of the command joins those that the Node named before and after the replacement.
- **Not a way out: `KLEYA_ALLOW_REVISION_MISMATCH=1`.** On this host it admits a `kleyad` of another build. `kleya-noded` compares revisions too, and the variable is not set on a Node. So a program can be started on a Node only with a `kleya` of the same build as its `kleya-noded`. This is why the free space is checked first: nobody could clean up a full disk on a Node that is half updated.
- **A message that stops being enough.** `space.rs` in `kleya-cli` answers an old `kleya-spaced` on a Node with `kleya node update`. It has to name the two commands that move the Space too.
- **Sizes.** For `aarch64-unknown-linux-gnu`, the files of v0.1.0-rc.9 have 17.2 (`kleyad`), 6.8 (`kleya-noded`), 20.8 (`kleya`), 30.5 (`kleya-spaced`) and 9.0 MiB (`kleya-enroll-aws`), 84.3 MiB in all. The four that follow `kleyad` take about 28 seconds at 20 Mbit/s, and in that time no program can be started.

### Pull requests

Each can be released by itself.

1. **The Node says what it has.** `target` in `Parked`, `ListBinaries`, `InstallProgram`, the argument `revision` of the other three binaries, the check before the rename and the longer limit. No command uses the new frames yet. A Node that is launched with it needs no `--from` later.
2. **`kleya node update` replaces everything.** The new section as a whole. `--core-binary`, `--binary` and `bin_dir` as a source go.
3. **`kleya cap update` loses `--node`.** Pull request 2 has made it superfluous.

The changelog of pull request 2 says that scripts now need `--yes`, what replaces the two options, and how a Node of an earlier release is updated once. That of pull request 3 names `kleya node update` for `kleya cap update --node`.

### Tests

With real `kleyad`, `kleya-noded` and `kleya-spaced` on loopback. Units and releases are fakes where nothing else is possible: a unit controller that starts and ends real processes, and a local release server as in the tests of `kleya update`.

- Each combination of a binary that is missing, equal and different on the Node. A second run right after a success pushes nothing and asks nothing.
- The command ends after each step: by SIGINT, by a refusal, and by a killed local `kleyad`. For each, compare the table in the spec with the Node, and finish with a second run.
- A new `kleyad` with the same revision and another digest. It is pushed, and one that goes back to the earlier file is reported as a failure although the revision is right.
- A `kleya-spaced`, `kleya` and `kleya-noded` of another revision, for another processor, or that do not start: refused before the rename, and the file on the Node is unchanged. A `kleya-noded` that reports the right revision and then does not register: rolled back.
- A Space with an open file and edits that are not flushed: same process before and after, the edits arrive in the bucket, and the message names the Space. After an unmount and an attach, its daemon has the new revision. A Space that this host has not configured is named without a command.
- A Node without the unit of `kleya-noded`, a directory that `kleyad` cannot write to, a binary that is a link, one that others can write to, one of 256 MiB and one byte more, and a systemd that does not answer: exit `2`, and nothing was pushed. A `kleyad` whose own directory is not `bin_dir`.
- Free space of one byte less than the files need, exactly as much, and one more. A disk that is full in spite of that during each push: refused, and nothing is left of the staged file.
- `--from`: all files, some of them with the rest from the release, some of them with a development build, none, and a file for another processor. With all files, no release server is asked.
- An older Node, whose `Parked` has no target: without `--from`, with a `DIR` that has only `kleyad`, with all files, and with a `kleyad` for another processor. `ListBinaries` is never sent to it. An earlier controller decodes a `Parked` with a target.
- Two commands at once, with a pause at each step of the first. Whatever the order, each file on the Node is whole at every moment, and a last run finds nothing to do.
- A release that lacks a file, has another digest or cannot be reached; a connection that breaks during the download. Nothing was pushed in any of them.
- No terminal and no `--yes`; an answer other than `y`; `--dry-run`, which downloads no binary and asks nothing.
- Text from the Node, such as a `refusal`, is escaped and bounded in every message. An answer to `ListBinaries` with a name twice, an unknown name or seven entries is refused, and a target such as `../x` is never part of a request.

Only a real Node shows the following. It is checked once by hand before pull request 2 is merged, and added to [`docs/e2e-aws.md`](../../docs/e2e-aws.md):

- From a Mac to a launched Node with Amazon Linux 2023, arm64 and x86_64: the restart through the sudo rule, `kleyad-restore`, and the C library of the image. Once from a Node of the last release, with `--from`.
- A mounted Space, on which a build runs in a `tmux` session, across the update.
- The time in which no program can be started, on a usual connection of an operator.

The two checks there that push a broken binary get a directory for each. The broken `kleya-noded` has to answer `revision`, or the Node refuses it before the rollback that is to be seen.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Remove item 6 of "Local and remote lifecycle operations", and let the last bullet of item 5 there link to the new section.
3. Fold the Type changes into the schema of the core.
4. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

Overlaps with other change specs. None has to come first:

- **[Notice hosts of a Space with an older Kleya](2026-12-30-space_versions.md)** prints `kleya cap update spaces --node <node>` for an outdated Space on a Node, in the block on `outdated` and in the errors that name both builds. With pull request 2 this becomes `kleya node update <node>`. The rest of its three commands stays. That spec also records the decision of the owner that led to this one. Whichever is merged second changes the text and the code. How hosts of different builds treat each other is settled there and not here.
- **[Let agents go on without the caller](2026-12-26-node_agent_jobs.md)** quotes "Restarting `kleyad` ends open sessions on the Node. Mounted Spaces keep running." and adds that tasks go on. If this change is merged first, that sentence belongs in "Programs and Spaces during the update", and the question names only programs that are no tasks. Its supervisor is the file of `kleya-noded`, which a running task keeps.
- **[Keep a lack of memory inside one session](2026-12-26-node_session_limits.md)** asks whether `kleya node update` should bring units too. See the open question below.
- **[Say what a launch waits for](2026-12-26-launch_progress.md)** and **[See the state of all Nodes at once](2026-12-26-node_health.md)** name `kleya node update` in messages that stay right. Both use `Park`, whose answer only gets a field.
- **[Shared cache of compiled results](2026-12-26-spaces_cache.md)** and **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** say that a Node keeps the `kleya` of its launch. After pull request 2 an update is enough. So does the guide in **[AWS resource setup](2026-12-26-aws_resource_setup.md)**, on launching development builds.
- **[More AWS compute backends](2026-12-26-aws_compute_backends.md)** runs units without systemd. There `kleyad` asks its supervisor whether it has the unit of `kleya-noded`, and gives no `refusal` if it has. Its copy of `kleyad` that belongs to root is not updated, as that spec says.
- **The open proposal for a choice of harnesses and tools on Nodes** (pull request 175) makes the first boot smaller and adds `kleya node install`. Its first boot installs the same Kleya binaries in the same directory, so nothing here changes. An installation that runs during an update ends like any other program, and is repeated. That command brings tools of others, and this one Kleya.

---

## Assumptions and open questions

**Assumptions**

- A running program keeps the file that it was started from after a rename, on Linux and macOS.
- A `kleyad` that completes a handshake can also receive its successor. Its confirmation ends the only way back that needs nobody on the Node. The loopback test of `InstallCore` covers this for each build.
- A `kleya-spaced` can open a local store that the one before it left, or refuses without changing it. This is needed today as well, after `kleya cap update spaces` and a restart.
- The machine of the operator reaches the release server, or the operator has the files in a directory.

**Decisions**

- *No compatibility with the options of today.* **`--core-binary`, `--binary` and `kleya cap update --node` go.** Kleya has no release yet that must be supported for long.
- *An older Node needs `--from` once.* **Not a guess at its processor.** The kind of a Node says that it runs Linux, but not on what. Trying both files would work, and be code for a single update of Nodes that live for days.
- *`kleya cap enable --node` stays as it is.* **It sends the file from `bin_dir`.** It adds a capability and updates nothing. On a launched Node without Spaces the file alone would not help, because the unit and `nfs-utils` are missing.
- *No `--json`.* **The exit code and `--dry-run` are enough.** No program reads the plan yet, and it would be another document to keep stable.
- *Both frames, `InstallCapability` and `InstallProgram`.* **No common one.** The first restarts a unit and is also for capabilities of third parties. The second does neither.
- *All six release binaries.* **Also `kleya-node-aws`, if it is there.** A machine that is a Node and a workstation would otherwise have a new `kleya` and an old plugin, which refuse each other.
- *Nothing is installed that was not there.* **An update adds no capability.** What a Node can do is chosen at its launch.
- *Downloads are not kept.* **A temporary directory.** A repeated command needs only what still differs.

**Open questions**

- *Should there be an option that remounts Spaces?* It would unmount each Space of the Node, stop if that fails, and attach it again with a new grant. For this `kleya` has to know the options of the last attach, and may not take them from the Node, whose answer is only a claim. *Recommendation:* not in this change. The two commands are printed, and an operator who has to run them often will say so.
- *Should one command update all paired Nodes?* Pushing is the smaller part. It has to be settled what happens with Nodes that do not answer or have ended, whether one question is enough for all, and what the exit code says if some fail. *Recommendation:* not in this change. A loop in the shell with `--yes` does it, and `kleya status` shows which Nodes are left. If it comes, it should follow the rules of [`kleya terminate --ended`](2026-12-30-ended_nodes.md).
- *Should the update also bring systemd units, the sudo rule and the restore scripts?* They are written at the first boot and belong to root, and `kleyad` may not write them. *Recommendation:* no. A change that needs a new unit says so in the changelog, and the Node is launched again. A second right as root on each Node is too much for this.
- *Should binaries travel compressed?* The archives of a release have less than a third of the size of the files. *Recommendation:* measure first, with the last check on a real Node. `kleya/node/1` has zstd already, and the receiver of `kleyad` would need a limit on the unpacked size.

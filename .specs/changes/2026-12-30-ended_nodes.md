# Change: Show Nodes that have ended in one line, and remove their records together

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** [`02-cli-surface.md`](../02-cli-surface.md), [`06-launch-and-connect.md`](../06-launch-and-connect.md), [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md), `kleya`

`kleya status` will name all Nodes that did not answer in one line for each provider, in place of two lines for each Node. `kleya terminate --ended` will ask the provider about every Node that this host has paired there, and remove the records of those that have ended, after one question. It never ends a Node that still runs.

---

## Motivation

An operator ran about 24 Nodes over two days. AWS took back at least nine of them, and the others were ended when their work was done. Afterwards `kleya status` had 19 Nodes that did not answer, 17 of them from that build and all of those gone. Each had a long line that says what could be the matter and a second line full of `-`. The three lines that needed attention came first, but the rest filled the screen, and an agent that reads the output pays for each line.

The records stay because only `kleya terminate NAME` removes one, for one Node at a time, with a question and an answer of the provider each. That care is right: a record holds the key to a Node. But a machine that is gone needs no care of its own, and nobody wants to repeat the command 17 times. So the records stay, and with them the 15 seconds that `kleya status` waits for a Node that will never answer.

---

## Affected spec pages

| Page | Change |
|---|---|
| [`02-cli-surface.md`](../02-cli-surface.md) | `kleya terminate --ended`; the hint of `kleya list` names it |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | New section "All Nodes that have ended" |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | One line for the Nodes that did not answer |

User documentation in the same delivery: [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `.specs/02-cli-surface.md` → Subcommands (Add, after the line of `kleya terminate`)

> ```text
> kleya terminate --ended [--provider NAME] [--yes]
> ```

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate` (Add, after `kleya terminate HANDLE`)

> - `kleya terminate --ended [--provider NAME] [--yes]` removes the records of all Nodes of the provider that have ended, after one question. It never ends a Node that still runs. See [All Nodes that have ended](../06-launch-and-connect.md#all-nodes-that-have-ended). A `HANDLE` or `--discard-unflushed` beside `--ended` is refused (`2`).

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate` (Modify)

Current text:

> 'kleya terminate NAME --provider aws' with the --region and --profile of its launch removes the record of one that is gone, and asks before it ends one that is not`.

Becomes:

> 'kleya terminate --ended --provider aws' with the --region and --profile of the launch removes the records of those that have ended, and ends none`.

### `.specs/06-launch-and-connect.md` → All Nodes that have ended (Add, after "A machine that is gone")

> ## All Nodes that have ended
>
> `kleya terminate --ended` looks at every paired record of the active provider and removes those of Nodes that will never run again:
>
> ```text
> $ kleya terminate --ended
> These Nodes have ended:
>   build-1  i-0123456789abcdef0  does not exist any more
>   build-2  i-0fedcba9876543210  terminated
> 2 others stay: 1 still runs or is stopped, 1 is in another account or region (123456789012/us-west-1)
> Remove the records of these 2 Nodes from this host? [y/N] y
> gone: id=i-0123456789abcdef0 name=build-1
> terminated: id=i-0fedcba9876543210 name=build-2
> ```
>
> 1. **Look.** `kleya` sends `describe` for each record to the plugin, at most `ENDED_NODES_ASKED_AT_ONCE` (4) at a time. A Node has ended if the answer has the state `terminating` or `terminated`, or if the machine [is gone](../06-launch-and-connect.md#a-machine-that-is-gone) by all three rules there. A record whose scope is not the one in the answer stays.
> 2. **Ask.** stderr has the list, and how many others stay and why. For another account or region it names the scope, so that the command can be repeated with that `--region` and `--profile`. The question gets a no by default and waits `TERMINATE_PROMPT_TIMEOUT_SECONDS` (60). `--yes` answers it. Without a terminal and without `--yes`, the command ends with `10` and changes nothing. If no Node has ended, nothing is asked and the exit code is `0`.
> 3. **Remove.** Each Node gets step 4 of [Terminate](../06-launch-and-connect.md#terminate): for one that the provider still shows, the plugin is asked to terminate it, so that it settles what a machine leaves behind, such as a spot request that would start another one. That cannot end a running Node, because a machine in one of these two states never runs again. Then the record goes. For one that is gone, only the record goes. Each record is read again first, and one that has changed meanwhile stays.
>
> stdout has one line for each record that was removed, as for a single Node. Afterwards, stderr names once the [stored secrets](../11-credentials-and-sso.md#stored-secrets) that these Nodes had got.
>
> A Node that cannot be asked about, or whose removal fails, stays, and the others go on. stderr names it with the reason, and the exit code is that of the first such failure. SIGINT ends the command with `130`. What was removed by then is on stdout.
>
> Edits of a Space that were on such a Node only are lost already, so nothing is asked about them. A Node that was enrolled by hand belongs to no provider and is not looked at.

### `.specs/cli/specs/01-command-tree.md` → Status of all hosts (Modify)

Current text:

> The first word of a line says what it is. All `problem` lines come first, then all `unknown` lines, then the hosts, then the Spaces.

Becomes:

> **Nodes that did not answer.** If two or more Nodes of one provider gave no answer at all within the time, they share one `unknown` line and have no `host` line:
>
> ```text
> unknown	-	4 Nodes did not answer within 15 s: build-1, build-2, build-3, dev-3. They may be starting, stopped or gone. 'kleya terminate --ended --provider aws' with the --region and --profile of their launch removes the records of those that have ended, and ends none
> ```
>
> The line has at most `LIST_MISSING_NODES_MAX` (10) names and the number of the others. `--json` still has an item for each Node, and so has the text for a Node that was named as a `HANDLE`. A Node that answered in part, one that was enrolled by hand, and one that could not be asked for another reason keep their own lines.
>
> The first word of a line says what it is. All `problem` lines come first, then all `unknown` lines, then the hosts, then the Spaces.

---

## Type changes

None. The items of `kleya status --json`, `node-provider/v1` and the exit codes stay as they are.

---

## Implementation notes

### What was looked at

- [`terminate.rs`](../../crates/kleya-cli/src/terminate.rs) has the steps for one Node, with the check for one that has ended and the three rules for one that is gone. [`bindings.rs`](../../crates/kleya-cli/src/bindings.rs) has the age of a record.
- [`status/node.rs`](../../crates/kleya-cli/src/status/node.rs) makes the line for a silent Node, and knows the difference between one that never answered and one that answered in part.
- A plugin is started for each request, so 24 records are 24 starts. Four at a time keep that short and do not reach the limits on requests of a provider.

### Pull requests

1. **`kleya terminate --ended`.**
2. **One line in `kleya status`**, and the hints there and in `kleya list`.

### Tests

- A fake plugin with one Node in each state, one that is gone, one with another scope, one without a scope, a record of 599, 600 and 601 seconds, one that the plugin gives an error for, and a Node enrolled by hand. Only those that have ended lose their record, and no `terminate` is sent for any other.
- A record that changes between the question and the removal; SIGINT during the look, at the question and between two removals; `--yes` with and without a terminal; no answer for 60 seconds.
- A `persistent` spot Node that has ended: its request is cancelled.
- `status` with none, one, two, ten and eleven Nodes that do not answer; two providers; a Node named as a `HANDLE`; one that answered in part. The same exit codes and the same `--json` as before.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **[See the state of all Nodes at once](2026-12-26-node_health.md)** changes the same section of the command tree. Whichever is merged second takes over the other's text.

---

## Assumptions and open questions

**Assumptions**

- `terminating` and `terminated` mean that a machine never runs again, as [the contract of the plugins](../nodes/specs/05-compute-provider-plugins.md) says.
- Nobody needs the record of such a Node. What it had got of secrets stays in the list of deliveries.

**Decisions**

- *The provider says what has ended.* **`--ended` follows the same rules as `kleya terminate NAME`, and `kleya status` removes nothing.** A Node that does not answer can be stopped, and its record holds the only key to it.
- *An option of `terminate`.* **Not a command of its own.** `kleya terminate` removes such a record today, and an operator looks for it there.
- *One question with all names.* **Not one for each Node.** Nothing that still exists is at stake.
- *One account and region at a time.* **As for every command of a provider.** The command says what is left and where.
- *No shorter wait in `kleya status`.* **15 seconds stay.** `kleya` cannot tell a Node that is gone from one behind a slow network without the provider, and `kleya status` needs no provider. Once the records are gone, nobody waits for them.
- *One line only from two Nodes on.* **A single silent Node keeps its own line.** It may well be a fault, and its line says more.

**Open questions**

- None.

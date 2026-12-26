# Change: Say what a launch waits for and why a Node is not ready

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, cli

`kleya-noded` will say why it is not ready, and every command that it refuses will show that reason. `kleya launch` will print a line for each stage that it reaches and for what it waits for, will end at once when the bootstrap has failed for good, and will print `ready:` only when the Node is ready. `kleya node exec` and `kleya connect` will get `--ignore-readiness`, so that a Node whose bootstrap failed can be examined without SSH. Commands on a Node that does not answer will say so, and `kleya list` will name paired Nodes that it does not show.

---

## Motivation

On the first launch of Kleya v0.1.0-rc.8 for its own development, a Node never became ready (see the change spec *Recognise the end of the first boot*, `2026-12-26-first_boot_readiness.md` on the branch `fix/first-boot-readiness`). Finding out why took hours, for these reasons:

- **The Node does not say what is wrong.** The probe returns a `bool` (`crates/node-daemon/src/readiness.rs`), `NodeFrame::Ready` carries only that, and `kleya` prints `node readiness probe reported not ready` for every cause.
- **`kleya launch` hides what it knows.** `enroll_and_wait_node_ready` in `crates/kleya-cli/src/node.rs` drops the error of each failed attempt to pair and to open a session. After 15 minutes it prints `timed out waiting for Node bootstrap readiness`.
- **The one line that it prints is wrong.** `run_launch` writes `ready: id=… name=…` to stdout as soon as the provider reports `running`, before the Node is paired. Nothing follows until the end.
- **A Node that is not ready cannot be examined.** SSH is off, and `kleya-noded` refuses every program, also one that would print the log of the bootstrap. It took another way into the instance to read it.
- **A Node that is still starting looks like a fault.** `kleya node exec` shortly after a launch or reboot says nothing for 15 seconds or more and then fails with `timed out waiting for authenticated kleya/core/1 session`.
- **`kleya list` hides running Nodes.** It asks the provider for one region. After `region` was changed, the Nodes of the old region were missing without a word, although they were paired, reachable and billed.
- **A failed bootstrap is waited for.** `cloud-init` runs the bootstrap script once for each instance. If it has ended with an error, waiting longer changes nothing.
- **Different versions look like a lost connection.** Both ends of `kleya/node/1` send their revision at once, and `kleya-noded` closes the session as soon as it has read another one. That drops its own revision if `kleya` has not received it yet. `kleya node exec` then says `io: unexpected end of file`, and `kleya launch` waits for 15 minutes for what cannot succeed. The same launch hides that `kleyad` on the Node has another revision, which its attempts to pair do name.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Reasons in `Ready`; `ignore_readiness` in `Start`; order of the revision check |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Progress lines, end of the wait, meaning of `ready:`, Nodes that do not answer |
| [`02-cli-surface.md`](../02-cli-surface.md) | `--ignore-readiness`, hint of `kleya list` |
| [`core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md) | Error codes `no-answer` and `revision-mismatch`; what `io` still covers |
| [`07-error-model.md`](../07-error-model.md) | What `CloudInitFailed` says; `RevisionMismatch` |
| [`design-guidelines.md`](../design-guidelines.md) | Progress of a long wait |
| [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) and [`core`](../core/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |
| [`canonical-types.schema.json`](../canonical-types.schema.json) | `Error` gets the variant `RevisionMismatch` with a `reason` |

User documentation: [`docs/nodes.md`](../../docs/nodes.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (exit `8`), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`launch`, `connect`, `node exec`, exit `8`) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (exit `8`).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

> `kleya-noded` answers `Check` first and closes the session without starting work if not ready.

Becomes:

> `kleya-noded` answers `Check` first. If it is not ready, it reads the next frame and closes the session without starting work, unless that frame is a `Start` with `ignore_readiness` and a `Run` or `Shell` request. That operation then follows the same rules for replay and for its first stream as any other.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Add)

A new subsection after the list of probes:

> ### Why a Node is not ready
>
> `Ready(true)` is `Ready { ready: true }`. With `ready: false`, `Ready` also has a `reason` and `is_final`. `reason` follows the rules for reasons above. `is_final` says that the result cannot change without an operator, so waiting is useless. The first check that fails gives the reason:
>
> | Probe | Finding | `reason` | `is_final` |
> |---|---|---|---|
> | `cloud-init` | No record | `cloud-init has written no record yet` | No |
> | `cloud-init` | The record cannot be used | `the cloud-init record cannot be read: <why>` | No |
> | `cloud-init` | A stage runs or is still to come | `cloud-init is running: stage '<stage>'`, or `cloud-init is between two stages` | No |
> | `cloud-init` | Every stage has ended, and one has errors | `cloud-init failed in stage '<stage>': <first error>` | Yes |
> | `cloud-init` | SSH is possible | `SSH is not off: port 22 accepts connections`, `SSH is not off: unit '<unit>' is not masked` or `SSH is not off: kleya-check-ssh failed` | No |
> | `cloud-init` | `systemctl` or the table of open ports gives no answer | `SSH cannot be checked: <why>` | No |
> | `command` | The program ended | `the readiness command ended with status <n>` | No |
> | `command` | It did not end within 5 seconds, or cannot be started | `the readiness command did not end within 5 s` or `the readiness command cannot be started: <why>` | No |
>
> A record can hold an error of any length and content, so `<why>`, `<stage>` and `<first error>` are cleaned and cut like every reason. `is_final` is only ever a hint for waiting: a Node that sets it wrongly delays nothing and gains nothing, because `kleya` ends its own wait and changes nothing on the Node. `kleya` waits for the answer to `Check` for at most `NODE_READY_REPLY_SECONDS_MAX` (45).
>
> `kleya-noded` also logs the reason at `info` whenever it differs from the last one.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Stream roles and control framing (Add)

After the paragraph about the first stream:

> **Order of the revision check.** `kleya` sends only the length of its revision, reads that of the Node, and then sends the rest. A Node of any release sends its own before it needs more than that first byte, so `kleya` always learns it. If the two differ, `kleya` fails with `RevisionMismatch` (74), names both and `kleya node update HANDLE`, and closes the session. `kleya-noded` that refuses a revision first waits until the controller has closed the session, for at most `NODE_REVISION_REFUSAL_SECONDS` (3), so that an older `kleya` receives its revision too.

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Current text:

> On a real launch, `kleya` verifies enrollment preflight (for `--enrollment secret`), generates a 32-byte random `launch_nonce`, invokes `Launch` + `WaitRunning` on `kleya-node-<provider>`, persists the pending `HostBinding`, and prints the Node summary (plus an `enroll with:` hint on `--enrollment fingerprint` without readiness).

Becomes:

> On a real launch, `kleya` verifies enrollment preflight (for `--enrollment secret`), generates a 32-byte random `launch_nonce`, invokes `Launch` + `WaitRunning` on `kleya-node-<provider>`, persists the pending `HostBinding`, and reports its progress as described in "Progress of a launch".

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Add)

Two new sections after this one:

> ## Progress of a launch
>
> stderr gets one line for each stage. Times count from the start of the command:
>
> ```text
> launched: id=i-0123456789abcdef0 name=dev provider=aws scope=<scope>
> running: 0 min 21 s; waiting for the Node to connect, for at most 15 min
> paired: 1 min 40 s; waiting until the Node is ready
> waiting: 1 min 41 s; cloud-init is running: stage 'modules-final'
> waiting: 2 min 41 s; cloud-init is running: stage 'modules-final'
> ```
>
> A `waiting:` line is printed when the reason changes, and otherwise every `LAUNCH_PROGRESS_SECONDS` (60). A reason that had a line within that time gets no other, so reasons that alternate do not fill the screen. If the first attempt of a stage takes that long, the reason is `it has not answered yet`. Before the Node is paired, the reason is the error of the last attempt to reach it. If a Space, `--machine` or `--remote-job` follows, a line `attaching space '<space>'`, `applying machine settings` or `running the job` says so.
>
> stdout gets the result. `ready:` is printed as soon as the Node is ready, before a Space, machine settings or a job, whose failure does not make the Node less ready:
>
> | Launch | stdout |
> |---|---|
> | Waited until the Node was ready | `ready: id=<id> name=<name>`, and at the end `connect with: kleya connect <name>` unless `--connect` is given |
> | `--no-wait-bootstrap` | `running: id=<id> name=<name>`, then `connect with: kleya connect <name>` |
> | `--enrollment fingerprint` | `running: id=<id> name=<name>`. The hints for the enrollment stay on stderr |
>
> `kleya` stops waiting when the budget is used up, or at once when `Ready` has `is_final`. Both are `CloudInitFailed` (8). The Node keeps running. stderr then shows the reason and what can be done:
>
> ```text
> the Node is not ready: cloud-init failed in stage 'modules-final': <first error>
> see its log with: kleya node exec dev --ignore-readiness -- sudo tail -n 50 /var/log/cloud-init-output.log
> end it with: kleya terminate dev
> ```
>
> If the Node was never paired, the first line is `the Node did not connect within 15 min: <last error>`, and the line about the log is left out, because `kleya node exec` cannot reach it either. It is also left out for a Node of another version, which `kleya node exec` refuses.
>
> ## Commands on a Node that is not ready
>
> Every command that opens a `kleya/node/1` session fails with `CloudInitFailed` (8) and `the Node is not ready: <reason>`. `kleya node exec` and `kleya connect` accept `--ignore-readiness`, which runs the program or shell all the same. stderr then begins with `the Node is not ready: <reason>`. Pairing and the check of the build revision are still required. The flag also passes over the check that SSH is off, so the line on stderr is the only sign of an open port.

A third one after "Progress of a launch":

> ## A Node of another version
>
> A launch pairs with `Park` and `allow_revision_mismatch`, because `kleya node update` needs a paired Node. If `kleyad` or `kleya-noded` on the Node has another revision than `kleya`, the launch ends at once with `RevisionMismatch` (74), which names both and `kleya node update`. The Node keeps running. `KLEYA_ALLOW_REVISION_MISMATCH=1` lets the launch go on.
>
> A local `kleyad` of another revision than `kleya` refuses every Node of this release, so a launch that waits fails with `Io` (74) and names `kleya daemon stop` before it launches anything, unless that variable is set.

### `.specs/06-launch-and-connect.md` → Handle resolution (`connect`, `node`, `terminate`) (Add)

A new section after this one:

> ## Commands on a Node that does not answer
>
> If the Node has not answered after `NODE_WAIT_HINT_SECONDS` (3), the command prints `waiting for Node 'dev' to answer` on stderr. A request that carries a binary gets no such line, because the transfer itself can take minutes, and neither does a wait that says itself what it waits for. If the Node does not answer in time, the command fails with `Io` (74) and:
>
> ```text
> Node 'dev' did not answer within 30 s. It may be starting, stopped or without a network. 'kleya list' shows its state
> ```
>
> The time is the one that the command has waited: `kleyad` dials the Node for up to 15 seconds and then waits 15 seconds for the Node to dial. The command does not wait for longer: only `kleya launch` knows that a Node is about to come up.

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` (Add)

> - `kleya list` compares its answer with the paired `HostBinding` records of the same provider. For those that the answer lacks, stderr gets one line, with at most `LIST_MISSING_NODES_MAX` (10) names and the number of the others: `paired, but not in this answer: dev (123456789012/us-west-1). They are in another region or account, or were ended without kleya. 'kleya node revoke NAME' forgets one that is gone`. A `pending` or `revoked` record is never named. stdout, `--json` and the exit code do not change.

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Add)

A bullet:

> - `kleya node exec` and `kleya connect` accept `--ignore-readiness` to examine a Node whose bootstrap has failed or is still running. See [Commands on a Node that is not ready](../06-launch-and-connect.md).

### `.specs/core/specs/03-capability-bus-ipc.md` → Control framing and stream-claim protocol (Modify)

In the entry **Failed remote requests**, current text:

> - `io` — the Node cannot have acted on the request. No session was reached, the connection was lost or a time limit passed during the handshake, the revisions differ, or the frame or the pushed body was not completely handed to the connection.

Becomes:

> - `io` — the Node cannot have acted on the request. The connection was lost or a time limit passed during the handshake, or the frame or the pushed body was not completely handed to the connection.
> - `revision-mismatch` — the `kleyad` of the Node has another revision and was not asked. The exit code is that of `io` (74).
> - `no-answer` — no connection with the Node was reached in time, so it cannot have acted on the request. The exit code is that of `io` (74), and `kleya` says that the Node did not answer.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> | 8 | `CloudInitFailed` | Node readiness check failed or exceeded its 900-second budget |

Becomes:

> | 8 | `CloudInitFailed` | The Node is not ready, its bootstrap has failed, or it did not become ready within 900 seconds. The text has the Node's reason |

In the row of `Io` (74), the variants become `Io`, `RevisionMismatch`.

### `.specs/design-guidelines.md` → Interaction and adaptation (Modify)

In the row **Launch**, current text:

> | Launch | Distinguish a running Node from `kleya/core/1` enrollment and `kleya-noded` readiness. A provider `running` state alone proves neither readiness condition. |

Becomes:

> | Launch | Distinguish a running Node from `kleya/core/1` enrollment and `kleya-noded` readiness. A provider `running` state alone proves neither readiness condition. Say what a wait of more than a few seconds is for when it begins, when the reason changes, and at least once a minute. |

---

## Type changes

`NodeFrame` in `nodes/specs/canonical-types.schema.json`. The variant `ready` becomes:

```json
{
  "oneOf": [
    {
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "ready"],
      "properties": { "kind": { "const": "ready" }, "ready": { "const": true } }
    },
    {
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "ready", "reason", "is_final"],
      "properties": {
        "kind": { "const": "ready" },
        "ready": { "const": false },
        "reason": {
          "type": "string",
          "minLength": 1,
          "maxLength": 200,
          "not": { "pattern": "[\\u0000-\\u001f\\u007f-\\u009f]" }
        },
        "is_final": { "type": "boolean" }
      }
    }
  ]
}
```

The variant `start` gets one optional field:

```json
{ "ignore_readiness": { "type": "boolean", "default": false } }
```

In Rust, `NodeFrame::Ready { ready, reason: Option<String>, is_final: Option<bool> }`, and `NodeFrame::validate` refuses a `reason` or `is_final` with `ready: true` and a missing one with `ready: false`.

In `core/specs/canonical-types.schema.json`, `code` of the bus error gets the values `no-answer` and `revision-mismatch`.

---

## Implementation notes

Six parts. The first three are in this order, and the others are independent.

1. **Reasons.** `readiness::evaluate` returns `Result<(), NotReady>` with `NotReady { reason, is_final }`. `sanitize_reason` in `session.rs` cleans the text. `open_verified_node_session` puts the reason into `CloudInitFailed.status`. The variant prints `bootstrap readiness failed: {status}` now; it becomes `{status}` alone, so that the texts of this change are printed as they stand. This applies on top of *Recognise the end of the first boot*, whose reader of the record gives most of the reasons.
2. **Progress.** One type `WaitReport` in `kleya-cli` decides when to print. It takes the current time as an argument, so tests need no clock. `enroll_and_wait_node_ready` passes it the error of each attempt instead of dropping it, and gives up on `is_final`. The line `ready:` moves into `finish_launch_bootstrap`, behind the wait.
3. **`--ignore-readiness`.** The server reads the `Start` that follows a refused `Check`. The replay rules stay the same.
4. **Unanswered Nodes.** The last error of `acquire_fresh_controller_session` in `crates/kleya-daemon/src/core_session.rs`, which also covers a dial that failed, gets its own `BusErrorCode`, `no-answer`, from which `kleya` makes the text. The hint is printed by `kleya`, which knows how long its request to `kleyad` has taken.
5. **`kleya list`.** Reads the records with `BindingStore` and compares `host_id`. *More AWS compute backends for Nodes* (`2026-12-26-aws_compute_backends.md` on the branch `spec/aws-compute-backends`) changes the columns of the same command and adds `unread`, the backends that the plugin could not read. Whichever is merged second leaves out the hint while `unread` is not empty.
6. **Versions.** `exchange_node_revision` in `node.rs` and `verify_revision` in `session.rs` change the order. `kleya_core::Error` gets `RevisionMismatch { reason }`.

Tests:

- One unit test for each row of the table of reasons, with recorded `cloud-init` records and a temporary `/proc/net/tcp`. A `reason` of 199, 200 and 201 characters, and one with a line feed in the error of `cloud-init`.
- `WaitReport`: same reason after 59, 60 and 61 seconds; a changed reason at once; no line for a reason that alternates faster than the poll.
- `crates/kleya-cli/tests/unified_cli.rs`, with the fake provider and a scripted `kleyad` and `kleya-noded`, which can give any reason in any order: stdout has no `ready:` before the Node is ready; a final reason ends the command with `8` long before the budget; `--no-wait-bootstrap` prints `running:`.
- A paired Node that is not running: no hint after 2 seconds and one after 3, the text, and `74`. A Node that answers after 5 seconds: the hint, and success.
- Two revisions, over a stream whose Node acts as `kleya-noded` of v0.1.0-rc.8 and closes at once, and over one whose controller acts as `kleya` of that release: both learn the other revision. A launch whose Node has another `kleyad` or `kleya-noded` ends with `74` long before the budget, and its Node is paired.
- `kleya list` with the fake provider: no record, all listed, one missing, 10 and 11 missing, a revoked and a pending one (neither is named), and `--json` with an unchanged stdout.
- Loopback session: a not-ready Node refuses `Run`, runs it with `ignore_readiness`, and refuses `Configure`, `Store`, `Fetch`, `Apply` and `Terminal` with it.

---

## Merge plan

- **Order:** after *Recognise the end of the first boot*, which changes the list of probes on the same page.
- **Interim state:** none. `kleya` and `kleya-noded` of different builds refuse each other already, so the frame needs no compatible form.

---

## Assumptions and open questions

**Assumptions**

- The first entry in `errors` of a stage names the cause well enough to act on. For a failed bootstrap script it usually says only that a script failed, so the log is needed as well.

**Decisions**

- *Where the diagnosis comes from.* **The probe itself.** A separate `kleya node diagnose` could disagree with the check that refuses the session.
- *A failed bootstrap ends the wait.* **Yes, for `cloud-init` errors only.** The other findings can end by themselves, for example when `kleya-check-ssh` succeeds on the next try.
- *A way into an unready Node.* **An explicit flag on two commands.** The controller is already authenticated, and the check protects against using a half-installed Node by accident, not against its owner. A job, a copy or machine settings are not needed to read a log.
- *Asking all regions in `kleya list`.* **No, only a hint.** A request to each region is slow, needs permission in each, and a Node of another account would still be missing. The local records know which Nodes there are.
- *Provisional results.* **stdout has `ready:` only for a ready Node.** Scripts read it, and the word was wrong.
- *Which end speaks first.* **The Node.** Only `kleya` can say what to do, and Nodes of v0.1.0-rc.8 are in use. Sending one byte first costs no round trip and needs nothing new on the Node.

**Open questions**

- (None at this stage.)

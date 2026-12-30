# Change: Keep a lack of memory inside one session

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, with additions to core, cli, bootstrap and the error model

On a launched Node, `kleya-noded` will put every session into a control group of its own. If memory runs out, the kernel will end a process of a session, and `kleya-noded`, `kleyad`, `kleya-spaced` and the other programs of the Node will go on. All programs together will get 85 % of the memory of the Node, and one session at most 80 % of that, so that a single build that grows without end reaches its own limit and not that of the others. `--memory SIZE` will set another limit for one session, and `memory` in the machine settings for every session. `kleya` will say that memory ran out and which limit was reached, and will exit with the new code `77` if the program then failed. An interactive shell keeps its own status.

---

## Motivation

All programs that `kleya-noded` starts are in the control group of `kleya-noded.service`. That unit has the default `OOMPolicy=stop`: when the kernel ends one process of the group for lack of memory, systemd stops the whole service. On 2026-12-26 this happened on two Nodes. The kernel ended one linker of a parallel test build, and systemd then ended the coding agent beside it, on the second Node three agents. The build alone would have failed with a message that its agent could have read and acted on.

The operator saw only `io: early eof`. Nothing said that memory was the cause, so the obvious next step was to start the same work again.

The accepted change specs do not cover this. *More AWS compute backends* sizes Nodes, and *Say what a launch waits for* explains Nodes that do not answer, not sessions that end.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | New section on control groups and memory, end of a session without a result |
| [`nodes/specs/02-machine-and-jobs.md`](../nodes/specs/02-machine-and-jobs.md) | `memory` in `RemoteMachine` |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | Unit table: `kleya.slice` and the settings of `kleya-noded.service` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | The template installs both |
| [`02-cli-surface.md`](../02-cli-surface.md) | `--memory`; exit status of foreground commands |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Exit status of foreground commands |
| [`07-error-model.md`](../07-error-model.md) | `77` (`MemoryExhausted`), and what foreground commands pass through |
| [global](../canonical-types.schema.json) and [`nodes`](../nodes/specs/canonical-types.schema.json) schemas | Fold in [Type changes](#type-changes) |

User documentation: [`docs/nodes.md`](../../docs/nodes.md) (a section "Memory", the machine settings, and the commands for a host that was set up by hand), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`--memory`, exit `77`), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (exit `77`, and a session that ends without a result) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (exit `77`: use fewer parallel jobs or a larger Node, do not repeat the command unchanged).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Pipe and PTY rules (Add)

A new section after this one:

> ## Control groups and memory
>
> On Linux with cgroup v2, `kleya-noded` puts each session into a control group of its own. A session here is what one `Run`, `Shell`, `Terminal` or `Apply` request starts, with everything that these programs start themselves.
>
> ```text
> kleya.slice                      MemoryMax=85%
> └── kleya-noded.service          Delegate=memory, OOMPolicy=continue
>     ├── daemon                   kleya-noded itself
>     ├── session-<op-ID>          one session, memory.max=80% of the above, or its own limit
>     └── session-<op-ID>
> ```
>
> **How it gets there.** `Delegate=memory` lets the unprivileged `kleya-noded` make groups below its own and set their limits. It needs no `sudo` and no call to systemd. At its start it moves itself into `daemon`, because a group with processes of its own cannot divide memory among its children. It does so only if the group was delegated to it: the group has the mark of systemd (`user.delegate`), or belongs to the user of `kleya-noded` below one that does not. Write access alone is not enough, because systemd takes back what it has not delegated. A program is started through `kleya-noded` itself, which enters the group of the session and then replaces itself by the program. No process of the session is therefore ever outside the group.
>
> **When memory runs out.** The kernel ends one process, the one that uses the most. It does not end the whole session, so an agent whose build lost its linker goes on and can read the error. An agent that itself uses more than each compiler of its build can be the one that is ended. A build in a session of its own rules that out.
>
> | What is used up | Where the kernel looks for a process |
> |---|---|
> | The limit of a session | In that session only |
> | The 85 % for all programs of the Node | In all sessions. It takes at least two that use much, because one alone reaches its own limit first. The process that is ended is usually of the session that grew, but can be of another with a larger process. Only limits that together stay below the 85 % rule that out |
> | The memory of the whole machine | Everywhere, but programs of sessions first |
>
> The last row holds because each program starts with an `oom_score_adj` of at least `SESSION_OOM_SCORE_ADJ` (500), and the daemons of Kleya with 0. On Linux it also applies where there are no control groups. The 15 % outside of the slice are for the kernel, `kleyad`, `kleya-spaced` and the system. Edits in a Space depend on the two daemons, and a program that writes to the mount can only go on if `kleya-spaced` has memory.
>
> **Limits.** Without a setting, a session may use `SESSION_MEMORY_PERCENT` (80) percent of the tightest `memory.max` above it, or of the memory of the machine if that is less. On a launched Node that is 68 % of the memory, and at least 17 % stay for the other sessions. `kleya-noded` computes it when the session starts. `--memory` replaces it for a session, and `memory` in `RemoteMachine` for each session without `--memory`. The size is a whole number with `MiB` or `GiB`, from `SESSION_MEMORY_BYTES_MIN` (64 MiB) to `SESSION_MEMORY_BYTES_MAX` (16 TiB). A limit above the 85 % is accepted, and then only the 85 % count. The page cache counts as memory, but the kernel gives it up before it ends a process.
>
> **Files in memory.** Files in `/tmp` count as memory where that is a `tmpfs`, as on Amazon Linux 2023. Ending a process does not free them, so a session that fills `/tmp` can lose one process after the other. The limit of the session keeps that inside it. The files stay after the session, and then count for all programs together until somebody deletes them.
>
> **Without control groups.** macOS, most containers, and Linux hosts whose unit does not have these settings start programs as before, and `kleya-noded` logs the reason once. A request with a limit is refused there with `Invalid`, for example `this Node cannot limit memory: kleya-noded has no control group of its own`, and so is a machine document with `memory`. A limit is never ignored silently. `kleya-noded` opens the streams of a program before it refuses one, because a `kleya` of an earlier revision waits for them before it reads the answer. If the group of one session cannot be made although others could, a session without `--memory` and `memory` starts without one and `kleya-noded` logs why: a Node on which nothing starts could not be repaired. A request whose operation ID belongs to a session that has not ended is refused.
>
> **What the caller is told.** `kleya-noded` reads how many processes of the session the kernel has ended when the program has ended, and sends that in `Finished` as `memory`. `kleya` prints one line on stderr:
>
> ```text
> memory ran out: the kernel ended 1 process of this session, which reached its limit of 8 GiB. The program ended with status 101
> memory ran out: the kernel ended 1 process of this session, because all programs on the Node together reached 26.1 GiB. The program ended with status 137
> memory ran out: the kernel ended 1 process of this session, because the machine had no memory left. The program ended with status 137
> ```
>
> The line names a loss in this session only. A session that lost nothing gets none, whoever used up the memory. If the command fails with `77`, the line is its error message. If the output of the program ended within a line, `kleya` ends that first. Processes in groups that the programs made below that of the session count as well. If one of those reached a limit that a program had set there, the line says `which reached its limit` without a size.
>
> For `kleya node exec`, `kleya node harness` and `kleya node apply`, a status other than `0` becomes `77`. With `0` the program has coped with the loss, and the command exits `0`. A status of `75` stays, because [a lost workspace](../07-error-model.md#exit-code-mapping) needs another answer. For `Apply` this holds for the job as a whole. `kleya connect` and the shell of `kleya launch --connect` print the line and keep the status of the shell, which is that of the last command in it.
>
> A request that fails without a status, for example because the next step of a job names a program that was never built, returns `Failed` as usual (74), and its reason ends with `(the kernel had ended 1 process of this session for lack of memory)`. If the program ended with `0` but some of its output was lost, the command prints the line and returns `Io` (74). If SIGINT ends `kleya` after `Finished` has arrived, for example while the rest of the output is on its way, it prints the line and exits `130`. A long reason is cut so that the note about the loss stays. A controller of another revision, which only `KLEYA_ALLOW_REVISION_MISMATCH=1` admits, gets `Finished` without `memory`: an older one would refuse the frame and lose the status too.
>
> **End of a session.** Signals go to the process group, as described above. A program that has left it, such as the server of `tmux` or a build daemon, goes on in the control group and stays under the limit of the session that started it. `kleya-noded` tries to remove the group of a session when that ends, and those that were not empty then whenever another session begins or ends. Groups that the programs made below it go with it, once no program is left in any of them. A stop or restart of `kleya-noded.service` ends everything that is left.

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Pipe and PTY rules (Add)

After the bullet **End of the output**:

> - **End without a result:** If the control stream ends before `Finished`, `kleya connect`, `node exec`, `node harness` and `node apply` return `Io` (74) and `the connection to Node 'dev' ended before the program did. kleyad or kleya-noded may have restarted there, and the program was then ended`. `node configure`, `node copy` and `node terminal`, which wait for an answer and not for a program, return `the connection to Node 'dev' ended before it answered. kleyad or kleya-noded may have restarted there` (74). The Node can have carried out the request all the same.
> - **Refusal while `kleya` waits for something else:** From `Start` on, `kleya` reads the control stream also while it opens a stream, waits for one of the Node, or sends or receives a document or file. `Invalid`, `Failed` and the end of the control stream end the command at once. Any other frame that is read early counts once that wait is over, because `kleyad` announces streams over another connection. If the program has ended and its streams do not open, its output is lost: a status other than `0` is kept, and `0` becomes `Io` (74). If a stream breaks first, `kleya` waits up to `NODE_REASON_SECONDS_MAX` (5) for the reason of the Node, and reports that in place of the broken stream. An error of this host, such as a file that cannot be read or written, is reported without that wait. If a stream with output of a program is open already, `kleya` first passes on what has arrived of its output, until nothing has come for `LOST_OUTPUT_PAUSE_MILLIS` (500). After a refusal `kleya` drops its connection to `kleyad`, which then closes the session.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Machine settings (`RemoteMachine`) (Modify)

Current text:

> and absent/null `terminal` means none.

Becomes:

> absent/null `terminal` means none, and absent/null `memory` means that a session has [the usual limit](../nodes/specs/03-process-io-and-terminals.md). `memory` is a size such as `"8GiB"` and applies to sessions that start later.

### `.specs/core/specs/04-supervision-and-updates.md` → Independent unit topology (Modify)

Current text:

> | `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock` |

Becomes:

> | `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock`; `Slice=kleya.slice`, `Delegate=memory`, `OOMPolicy=continue`, so that a lack of memory in [one session](../nodes/specs/03-process-io-and-terminals.md) does not stop it |
> | `kleya.slice` | None | `MemoryMax=85%` for `kleya-noded` and all programs that it starts. `kleyad` and `kleya-spaced` are outside |

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> and `kleya-noded.service` (`ExecStart=/opt/kleya/bin/kleya-noded serve --system-node`), plus the template unit

Becomes:

> and `kleya-noded.service` (`ExecStart=/opt/kleya/bin/kleya-noded serve --system-node`, in `kleya.slice`, which limits the memory of all programs to `NODE_PROGRAMS_MEMORY_PERCENT` (85)), plus the template unit

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Add)

A bullet:

> - `kleya connect`, `kleya node exec`, `kleya node harness` and `kleya node apply` accept `--memory SIZE`, for example `--memory 8GiB`. It limits [the memory of this session](../nodes/specs/03-process-io-and-terminals.md) and replaces `memory` of the machine settings. A size that is not valid, or a Node that cannot limit memory, is refused (`2`) and nothing is started. `kleya node terminal` has no such option, because the terminal server can be running already.

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Current text:

> reserve stdout for child bytes and return child exit status (or `128 + signal`) directly.

Becomes:

> reserve stdout for child bytes and return child exit status (or `128 + signal`) directly. The first two return `77` in place of a status other than `0` and `75` if [memory ran out](../nodes/specs/03-process-io-and-terminals.md) in the session.

### `.specs/cli/specs/01-command-tree.md` → Stream and JSON contract (Modify)

Current text:

> reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly.

Becomes:

> reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly, or `77` if the program on a Node failed after [memory ran out](../nodes/specs/03-process-io-and-terminals.md), unless its status is `75`.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

A row after `76`:

> | 77 | `MemoryExhausted` | The kernel ended a process of the session on a Node for lack of memory, and the program did not end with `0`. The text has the limit that was reached and the status of the program |

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> pass through child exit status (or `128 + signal`) separately from `ExitCode`.

Becomes:

> pass through child exit status (or `128 + signal`) separately from `ExitCode`. The exception is `77`, which `kleya node exec`, `kleya node harness` and `kleya node apply` return in place of a status other than `0` and `75`.

### `.specs/07-error-model.md` → Assumptions and open questions (Add)

> - *Dedicated exit code `77` (`MemoryExhausted`).* **Distinguish a lack of memory from a program that failed by itself.** Repeating the same command does not help, while fewer parallel jobs or a larger Node does. The status `137` alone does not show it: any `SIGKILL` gives that, and a build tool that loses a compiler exits with a status of its own.

---

## Type changes

[`canonical-types.schema.json`](../canonical-types.schema.json) gets `MemorySize`. `RemoteMachine` gets the optional property `memory`, a `MemorySize` or null. `ExitCode` gets `77`. `Error` gets the variant below:

```json
{
  "$defs": {
    "MemorySize": {
      "description": "From 64MiB to 16384GiB (16 TiB). The code checks the range.",
      "type": "string",
      "pattern": "^[1-9][0-9]{0,7}(MiB|GiB)$"
    },
    "ErrorMemoryExhausted": {
      "$comment": "A variant in Error.oneOf, not a definition of its own.",
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "reason"],
      "properties": { "kind": { "const": "MemoryExhausted" }, "reason": { "type": "string" } }
    }
  }
}
```

[`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) gets `MemoryShortage`. The variants `run`, `shell` and `apply` of `NodeRequest` get the optional property `memory`, a `MemorySize` or null. The variant `finished` of `NodeFrame` becomes the second definition:

```json
{
  "$defs": {
    "MemoryShortage": {
      "type": "object",
      "additionalProperties": false,
      "required": ["ended", "scope"],
      "properties": {
        "ended": { "type": "integer", "minimum": 1, "maximum": 4294967295, "description": "Processes of the session that the kernel ended." },
        "scope": { "enum": ["session", "node", "machine"] },
        "limit_bytes": { "type": "integer", "minimum": 1, "description": "Absent for machine, or if it is not known or a program set it." }
      },
      "if": { "properties": { "scope": { "const": "machine" } } },
      "then": { "properties": { "limit_bytes": false } }
    },
    "NodeFrameFinished": {
      "$comment": "The variant finished in NodeFrame.oneOf, not a definition of its own.",
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "status"],
      "properties": {
        "kind": { "const": "finished" },
        "status": { "type": "integer" },
        "memory": { "$ref": "#/$defs/MemoryShortage" }
      }
    }
  }
}
```

---

## Implementation notes

### What was tried

On 2026-12-26 on Amazon Linux 2023 (systemd 252, kernel 6.18), with transient units of their own and limits of 16 to 200 MiB:

- With `User=` and `Delegate=memory`, the user may write `cgroup.procs` and `cgroup.subtree_control` of the unit's group, but not its `memory.max`, which belongs to root. The limit for all programs therefore has to come from systemd.
- With `Delegate=`, `OOMPolicy` is `continue` unless it is set. The unit went on after kills in groups below it.
- A process that is ended because of its session's limit counts as `oom_kill` in `memory.events.local` of the session, and the session's `oom` is not 0. If the limit of the slice was the cause, the session has `oom_kill` and an `oom` of 0, and the slice has `oom`. That is how `scope` is found: `session` if `oom` of the session is not 0, or else `node` if `oom` of the slice has grown since the session began, or else `machine`.
- A process that used more than the limit of its group was ended, and a process in a group beside it and the shell that had started it went on.
- A program of a session can write the `memory.max` of its own group and move itself to the group of another session. It cannot leave the unit: the write to `cgroup.procs` above it is refused.
- `MemoryMax=85.25%` is accepted and kept exactly.
- A process with `oom_score_adj` 500 was chosen from a group that also held one with 0.
- After `SIGKILL` of the daemon, systemd ended what was left and restarted the unit normally, because `KillMode` is `control-group`. With `KillMode=process` and programs left in the groups, every restart failed with `219/CGROUP`: systemd 252 cannot start a process in a group that already divides its memory. `DelegateSubgroup=` solves that from systemd 254 on. This is why sessions cannot outlive `kleya-noded` in this design.

### Pull requests

1. **End of a session while its streams open.** Useful alone and needs no change of the specs apart from the two bullets after **End of the output** and a line in [`04-file-copy.md`](../nodes/specs/04-file-copy.md) and [`07-error-model.md`](../07-error-model.md). Pull request 102 has done the part about the interrupt, for every wait of these commands (see [SIGINT handling](../02-cli-surface.md#sigint-handling)): `wait_or_cancel` drops the work of the command, and `kleyad` then closes its session. What is left is that nothing reads the control stream while `kleya` opens `INPUT` and waits for `OUTPUT` and `STDERR` in `pump_interactive_session` of [`node.rs`](../../crates/kleya-cli/src/node.rs), or for the streams of a step in `follow_job`. If the Node refuses a program before it opens them, for example because the `cwd` of the machine settings is gone, its `Invalid` is not seen, and the command ends after 30 seconds with an error about the stream.
   - Both waits get a `select!` with the control stream, and so do those of `node configure` and `node copy`, and the documents of a job: there too, a Node can refuse before `kleya` reads its answer. Only the output of a step is copied without it, because the Node ends both streams if it gives up, and what has arrived is to be shown. `Invalid`, `Failed` and the end of the stream end them at once. A `Finished` that is read early is kept until the streams are there, because `kleyad` announces those over another connection.
   - The read of a frame can be dropped half way, so one `FrameReader` has to serve these waits and `follow_process`. `Control` in `crates/kleya-cli/src/node_control.rs` has it, and keeps the frame that is read early.
   - The end of the stream becomes one of the two messages of **End without a result** wherever a session waits for an answer to `Start`. Until then it was `io: early eof`. A session that ends before `Start` keeps that text, because nothing was asked for yet.
   - A stream that `kleya` can no longer write or read has mostly broken because the Node gave up. `NODE_REASON_SECONDS_MAX` (5) in `limits.rs` bounds the wait for its reason.
2. **A shortage no longer stops everything.** `SESSION_OOM_SCORE_ADJ`, the slice and the three settings of the unit in `append_systemd_units` of [`bootstrap.rs`](../../crates/kleya-node-aws/src/bootstrap.rs), the snapshots, and the control groups without `--memory`. `docs/nodes.md` gets the files for hosts that were set up by hand or launched earlier, because `kleya node update` replaces binaries and not units:

   ```ini
   # /etc/systemd/system/kleya.slice
   [Slice]
   MemoryMax=85%

   # /etc/systemd/system/kleya-noded.service.d/sessions.conf
   [Service]
   Slice=kleya.slice
   Delegate=memory
   OOMPolicy=continue
   ```

   followed by `sudo systemctl daemon-reload` and `sudo systemctl restart kleya-noded`, which ends running sessions.
3. **Say it.** `MemoryShortage` in `Finished`, the line on stderr and `77`.
4. **`--memory` and `memory`.**

- A new `crates/node-daemon/src/groups.rs` finds the own group from `/proc/self/cgroup`, moves `kleya-noded`, and makes, reads and removes the groups of sessions. If any step at the start fails, `kleya-noded` goes back to where it was, there are no groups for as long as the daemon runs, and the reason is kept for refusals. Two cases need more than an error of the kernel, because writing works there: root in a unit without `Delegate=`, and a unit of the user's own service manager.
- `unsafe_code` is forbidden, so neither `pre_exec` nor `clone3` can be used, and moving a program after its start could miss what it has started by then. The helper is a hidden subcommand, `kleya-noded enter --group <path> --report <file> -- <argv>`, which writes `0` to `cgroup.procs`, raises `oom_score_adj`, and calls `CommandExt::exec`. It is started as `/proc/self/exe`, which still works after an update has replaced the file. `spawn_piped`, `spawn_pty` and `terminal::launch` put it in front of the argv. Without groups it is used on Linux for `oom_score_adj` alone.
- If `exec` fails, the helper writes the error kind to the empty file that `--report` names in the state directory, so that `program not found` and `program is not executable` stay as they are. In PTY mode, which had one message for every reason, they are new. The file is only a help: if the disk is full, the program starts without it, and the helper writes the error to stderr and ends with 127 or 126 like a shell. The helper is given to `run_node_daemon` as an option, because `/proc/self/exe` is another program in tests that run the daemon in their own process.
- The size is a type `MemorySize` in `kleya-core::remote`, parsed once for the option, the document and the frame.
- Constants in `limits.rs` of `kleya-core`: `NODE_PROGRAMS_MEMORY_PERCENT`, `SESSION_MEMORY_PERCENT`, `SESSION_MEMORY_BYTES_MIN`, `SESSION_MEMORY_BYTES_MAX`, `SESSION_OOM_SCORE_ADJ`. Compile-time assertions: both percentages are from 50 to 95, the minimum is below the maximum, and the score is from 1 to 1,000.

### Tests

- `MemorySize`: `63MiB`, `64MiB`, `65MiB`, `16383GiB`, `16384GiB`, `16385GiB`, `0GiB`, `8GB`, `8gib`, `1.5GiB`, ` 8GiB`, and a number that overflows 64 bits.
- `groups.rs` against a temporary directory with the files of recorded groups: each of the three scopes, no kill, a daemon that is not delegated, and cgroup v1.
- The usual limit: 80 % of a slice with a limit, of the machine without one, the lower of two limits above each other, and a value that is not a number of whole pages.
- Under `sudo systemd-run` with `Delegate=memory` in a transient slice of 128 MiB, in CI on Linux only, and skipped with a message elsewhere: a session with 64 MiB that uses more is `77`, while a second session and the daemon go on; the same without `--memory`; a session that fills a `tmpfs` of the test, while a second one goes on; two sessions that reach the limit of the slice together, where only the one that lost a process gets a line; a program that survives the loss of a child exits `0` with the line on stderr; a grandchild that has left the process group is still in the group; an empty group is removed. No test may use up the memory of the machine.
- `oom_score_adj` of a program is 500, that of the daemon is unchanged, and one of a daemon with 700 stays 700.
- Without groups: a program runs, `--memory` is `2` with the reason and starts nothing, and so is `node configure` with `memory`.
- `program not found`, `program is not executable`, exit status, signals, PTY size and arguments through the helper, with the helper's file replaced meanwhile.
- `kleya` against a fake Node: `memory` with status 0, 1, 75 and 137 gives 0, 77, 75 and 77, and for `kleya connect` 0, 1, 75 and 137; `ended` 0 and an unknown `scope` are an invalid frame (`74`); Ctrl-C after `Finished` with `memory` gives 130 and the line, once and on a restored terminal. For pull request 1: a Node that refuses a request or closes the session at any step after `Start` ends the command at once, for every command that starts a session. A `Finished` that arrives before the streams, in two parts, loses neither the output nor the status. Ctrl-C while the Node opens no stream is covered by `node_interrupt` since pull request 102.
- `docs/e2e-aws.md`: on a launched Node, a session with `--memory 256MiB` that uses more, beside `kleya connect`.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Fold the Type changes into both schemas. The two definitions with a `$comment` become variants.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and update `.specs/README.md`.

- **Order.** The pull requests are independent of each other and of the other change specs. `Finished`, `RemoteMachine` and the helper are the base of [agents that go on without the caller](2026-12-26-node_agent_jobs.md).
- **Other change specs.** [Start an agent on a Node in one step](2026-12-26-node_agents.md) adds `credentials` to the same requests and the section "Environment of programs" after the same heading. [Library](merged/2026-12-26-node_library.md) adds `library_env` to `run`. [Say what a launch waits for](2026-12-26-launch_progress.md) has changed other bullets of the same pages and added `ignore_readiness` to `Start`, beside `memory` in its request. Whichever is merged second keeps both.
- **Containers of AWS.** The Nodes on Fargate and MicroVMs of [More AWS compute backends](2026-12-26-aws_compute_backends.md) have no systemd, so they behave as described under "Without control groups". The supervisor in `kleyad` restarts `kleya-noded` if it ends and does not stop the others, so it needs no counterpart to `OOMPolicy`.

---

## Assumptions and open questions

**Assumptions**

- The kernel chooses by memory use and `oom_score_adj`. Kleya has no say beyond the latter.
- A program of a session can lower its `oom_score_adj` to that of `kleya-noded`, raise or remove the limit of its own session, and move itself to the group of another one. It then still counts for the 85 %, unless it uses `sudo`, which a launched Node allows for everything. All programs of a Node run as the same user, who is one trust boundary, so the groups protect against accidents and not against malice.
- 15 % of the memory is enough for the rest. On the Node of the trial, `kleya-spaced` had used at most 150 MB and `kleyad` 36 MB. A `kleyad` with many slow readers needs up to 136 MiB for each connection.
- [See the state of all Nodes at once](2026-12-26-node_health.md) shows how much of the 85 % the programs of a Node use. Nothing here depends on it.

**Decisions**

- *Way to a control group.* **Delegation to `kleya-noded`.** A transient scope of the system manager needs root for each session, and Amazon Linux 2023 has no `polkit` that could give that right alone. The manager of the user needs lingering and a second bus, and starts programs outside of the unit that the operator looks at.
- *One process, not the session.* **`memory.oom.group` stays 0.** The largest process is mostly a compiler or linker, and the agent that started it can use fewer jobs. Ending the session would lose the work of hours for the fault of one command.
- *Usual limit of a session.* **80 % of what all programs may use.** Without one, a single build that grows can cost another session its largest process, and a full `/tmp` can end all of them. With it, one session can never use up the memory of the others, and a build still gets 68 % of the machine. Two large builds at once can reach the 85 % together. A limit that rules this out for any number of sessions would be too small for one build. An operator who runs several agents knows how many, and sets `memory` once. `--memory` with the size of the machine gives one build all of the 85 %.
- *The common limit is a unit of systemd.* **`kleya.slice`, not a group that `kleya-noded` limits.** It also covers `kleya-noded` itself, can hold further units, and `systemctl set-property kleya.slice MemoryMax=…` changes it while programs run.
- *A percentage.* **85 %, without a smallest or largest reserve.** A unit cannot say "all but 2 GiB", and a script that computes it would have to run again after each change of the instance size. On a very large machine the reserve is larger than needed, and the operator can raise the value.
- *`oom_score_adj` of programs, not of the daemons.* **Raise the former.** Raising needs no right, so it also works in containers, on hosts set up by hand and after a mere update. Lowering that of three daemons would need their units, and the programs would inherit it.
- *`77` for every failure after a kill.* **Also if the program ended much later, but not for a shell or for `75`.** A shell for people often outlives many failures, and its status says nothing about them. Kleya cannot know what a build tool made of the loss. The line on stderr has the status of the program, so nothing is hidden. An agent that lost a compiler, recovered and then failed for another reason is reported with `77` too.
- *Memory only.* **No share of the processors, number of processes or disk.** None of them has ended a session so far. The groups are there if that changes.
- *A limit that cannot be kept.* **Refused.** An operator who sets one relies on it.
- *Processes that leave their process group.* **They live on, as before.** Terminal servers and build daemons are started this way on purpose.

**Open questions**

- *Should a limit apply to `kleya space exec` on the operator's own machine?* It starts programs without `kleya-noded`. **Recommendation:** no. The problem there is that of any program, and the operator can see it.
- *Should `kleya node update` bring the units too?* Nodes from before this change need the commands in the documentation, or have to be replaced. **Recommendation:** not here. `kleyad` has no right to write units, and Nodes are meant to be short-lived.

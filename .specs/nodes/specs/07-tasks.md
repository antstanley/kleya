# 07 — Tasks

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** nodes

A **task** is a program on a Node that goes on without the `kleya` that started it. A [`RemoteJob`](02-machine-and-jobs.md) is something else: a document with settings and steps that `kleya node apply` runs in the foreground. The types are in [`canonical-types.schema.json`](canonical-types.schema.json).

[Let agents on a Node go on without the caller](../../changes/2026-12-26-node_agent_jobs.md) proposes more: `kleya task wait` and `resume`, `--after`, and `--detach` with `--space` and `--preset`. None of that is built yet.

---

## Commands

```text
kleya node exec HANDLE --detach [--memory SIZE] -- PROGRAM [ARG...] < INPUT
kleya node harness HANDLE --detach [--memory SIZE] -- PROGRAM [ARG...] < PROMPT
kleya task list [HANDLE...] [--json]
kleya task log HANDLE ID [--follow]
kleya task stop HANDLE ID
kleya task remove HANDLE ID
```

For example:

```text
$ kleya node exec dev --detach -- cargo test
follow: kleya task log dev 3fa91c02 --follow
3fa91c02
$ kleya task list
dev    3fa91c02  running    started 2h ago  output 40s ago  -  cargo test
dev-2  c2d9e810  lost       started 1d ago  output 1d ago   -  codex exec -
```

**Start.** `--detach` takes everything that the command takes in the foreground, except `--pty`, `--ignore-readiness`, `--space` and `--preset`, which are refused with it (`2`). The program gets the same directory, [environment](03-process-io-and-terminals.md#environment-of-programs) and memory limit, also the usual one if none is given. `kleya` reads stdin to its end, at most `TASK_INPUT_BYTES_MAX`, and sends it. If stdin is a terminal, the program gets an empty input. stdout has only the ID, once the program runs. If it cannot be started, or the Node is not ready, the command fails as in the foreground. A command that does not fit the record (`TASK_NOTE_BYTES_MAX`) is refused (`2`), and the message says to put a long prompt on stdin. Arguments of a program can be read by every user of the Node while it runs, and they stay in the record of the task until that is deleted. A prompt with anything confidential therefore belongs on stdin.

`kleya node harness --detach` also gives the program the credentials that the Node has [for the attached Library](03-process-io-and-terminals.md#environment-of-programs), as in the foreground. `kleya node exec --detach` does not.

The ID is the first 8 hexadecimal digits of the operation ID, which `kleya` chooses. If the connection ends before the answer, the command exits `74` with `task 3fa91c02 may run on 'dev': kleya task list dev`. A start is never repeated by itself.

**`list`** asks the Nodes named, or all paired ones, `NODES_ASKED_AT_ONCE` at a time and for at most `NODES_ASKED_SECONDS` each. The columns are separated by single tabs: Node, ID, state, start, last output, workspace and program. The program is as it was typed, cut to `TASK_PROGRAM_CHARS_SHOWN` characters. If a Node does not answer, the others are printed, stderr names it with the reason, and the exit is `74`. The times are ages that the Node computes, so a clock that differs does not matter. `--json` prints one `NodeTasks` for each Node in an `items` envelope, also for a Node that did not answer.

**`log`** writes what is kept of stdout and stderr to the same streams of `kleya`, unchanged, and says on stderr how much is missing. With `--follow` it goes on until the task ends, and then says how on stderr. It exits `0` for a task with any status. If the connection ends, it exits `74`, and the task goes on.

**`stop`** sends `SIGTERM` to the process group of the program, after `TASK_STOP_GRACE_SECONDS` `SIGKILL`, and then ends what is left of the task, with `cgroup.kill` where there are control groups. It exits `0` once that is done, also if the task had ended before.

**`remove`** deletes the output and the record of a task that has ended or is lost. For any other it is refused (`2`).

**A Node that is not ready** refuses `--detach` (`8`). The other commands work there, because they start nothing: a task that has turned on SSH, for example, can still be read and stopped.

An ID that the Node does not have exits `3`. Ctrl-C ends `log` and `list` with `130`. It never ends a task. During `stop`, the Node completes the stop.

## States

| State | Meaning |
|---|---|
| `running` | The program runs |
| `ended` | The program has ended, by itself or through `stop`, and its status is known |
| `lost` | The Node shut down or restarted, or the supervisor was killed, while the program ran. `log --follow` gives the reason if the Node knows it. The output until then is there. Where there are control groups, no program of it runs any more. Elsewhere, on macOS and in containers, a program whose supervisor was killed can go on |
| `unknown` | The record was written by another revision and cannot be read. The task may still run |

What the program started itself ends with it, such as a build daemon. Without control groups, a process that has left the process group of the program goes on.

## What a task survives

| Event | The task | What the operator is told |
|---|---|---|
| The operator's machine sleeps or loses its network | Goes on | `log --follow` exits `74` |
| Restart, crash or update of `kleya-noded` or `kleyad` | Goes on | The same |
| `kleyad.service` is stopped, and started later. A restart is something else | Goes on. systemd then deletes the runtime directory with the socket of the task, so neither `kleya task stop` nor a revocation reaches it | `list` and `log` work. `stop` exits `74` and names the command that ends the task on the Node |
| Reboot of the Node | Is lost, and is not started again | `lost` |
| The Node is terminated, also a spot instance that AWS takes back | Is lost with its output | The Node does not answer (`74`) |
| `kleya node revoke`, and the Node gets the notice | Is ended, like every program in the foreground, and its secrets with it | Nothing, because nobody can ask the Node any more |
| `kleya node revoke`, and the Node does not get the notice (`76`), or is hostile | Goes on with the secrets that it has | stderr says that tasks may go on. Only the issuer of a secret can end it, and only the provider the Node |
| The disk is full | Goes on. New output is dropped | `log` says on stderr how much is missing |

## Running a task

Each task has a supervisor, `kleya-noded task <ID>`, which holds the pipes of the program, writes the output, waits for the end and records it. Where systemd runs `kleya-noded`, the supervisor is the unit `kleya-taskd@<ID>.service`:

```text
kleya.slice                      MemoryMax=85%
├── kleya-noded.service          sessions
└── kleya-taskd@3fa91c02.service
    ├── daemon                   the supervisor
    └── session-<op-ID>          the program, memory.max=80% of kleya.slice, or its own limit
```

The unit runs as the user of `kleya-noded.service`. `kleya-noded` starts it with `systemctl restart`, in the way in which [`kleyad` restarts units](../../core/specs/04-supervision-and-updates.md#rights-to-control-units), for which the [restart rule](../../05-bootstrap-rendering.md#restart-rule) gives the right already. A program of the same user could always do the same, and gains nothing by it: an ID without a waiting start ends at once. The unit is separate because everything in the group of `kleya-noded` ends when that service restarts. If `kleya-noded` runs under systemd and the unit is not installed, `--detach` is refused (`2`), and the message names the [section of the documentation](../../../docs/nodes.md#agents-that-go-on-without-you) with the command that installs it. Without systemd, on macOS and in containers, `kleya-noded` starts the supervisor itself, in a session (`setsid`) of its own.

**Start.** `kleya-noded` creates `tasks/<ID>/` in its state directory and refuses an ID that exists. The supervisor listens on a socket below the [runtime directory](../../core/specs/03-capability-bus-ipc.md#socket-layout-and-peer-security), whose path is short enough on every platform. `kleya-noded` checks that it is the same user, and sends the directory of the task, arguments, environment, input and memory limit through it. Secrets are therefore in no file, argument or unit property. The supervisor writes the input to a file without a name, which is stdin of the program. A start that takes longer than `TASK_START_SECONDS` is undone and has failed. So is one whose `kleya-noded` ends before it knows that the program runs. The same socket later takes the request to stop.

**Record.** `tasks/<ID>/` has mode `0700` and its files `0600`: the record, the output and, at the end, the result, written with a rename. The supervisor holds a lock on the record while it lives, and the record gets its name only when it is locked, so a task that is starting is never taken for a lost one. The file for the result gets its full size before the program starts, so that a full disk cannot turn an ended task into a lost one. No lock and no result means `lost`. A supervisor that is told to end by systemd ends the program and writes `lost` and the reason as the result. The record has a format number, which also counts for the messages on the socket. After an update that changes it, a task of the earlier one is `unknown` and goes on. `stop` then fails (`74`) and names what ends it by hand: `sudo systemctl stop` with its unit, or `kill` with the process ID of its supervisor.

**Output.** For each of stdout and stderr, the first `TASK_LOG_HEAD_BYTES` are kept, and at least the last `TASK_LOG_SEGMENT_BYTES`. What was between them is dropped. If the output cannot be written, the supervisor goes on reading and counts what it drops, so that the program does not block. The output can contain secrets that the program printed. Every program of the same user on the Node can read it, also another task, as it can read the input and the environment of the program itself. Tasks that must not see each other need Nodes of their own. From outside, only the paired controller of the Node can read it. After a new pairing that is the new controller, which could read the files anyway. Kleya copies it nowhere.

**Revocation.** `kleya-noded` ends all tasks when `kleyad` tells it that the controller [has revoked the Node](../../core/specs/01-identity-and-enrollment.md#revocation), as `stop` does. A start that arrives after that is refused, and one in progress is ended.

**Lifetime.** An ended or lost task is deleted after `TASK_KEEP_DAYS`, or earlier if there are more than `TASKS_KEPT_MAX`, the oldest first. This happens when a task starts and when `kleya-noded` starts.

## Limits

| Constant | Value | Meaning |
|---|---|---|
| `TASK_INPUT_BYTES_MAX` | 1,048,576 | Input of a task. More is refused (`2`) before anything is sent |
| `TASK_NOTE_BYTES_MAX` | 16,384 | Record of the command that `kleya` leaves for `list` |
| `TASKS_RUNNING_MAX` | 32 | Tasks on a Node that run. A further one is refused (`2`) |
| `TASKS_KEPT_MAX` | 64 | Ended and lost tasks that are kept |
| `TASK_KEEP_DAYS` | 7 | How long they are kept |
| `TASK_LOG_HEAD_BYTES` | 1,048,576 | Beginning of a stream |
| `TASK_LOG_SEGMENT_BYTES` | 8,388,608 | One of two parts of its end. A task needs at most 34 MiB, and all of them 3.2 GiB |
| `TASK_START_SECONDS` | 20 | Until the program runs |
| `TASK_STOP_GRACE_SECONDS` | 10 | From `SIGTERM` to `SIGKILL` |
| `TASK_UNIT_STOP_SECONDS` | 15 | `TimeoutStopSec` of the unit |
| `TASK_ANSWER_SECONDS` | 60 | Wait of `kleya` for each answer about a task, and for the next bytes of `log` without `--follow` |
| `NODES_ASKED_SECONDS`, `NODES_ASKED_AT_ONCE` | 15, 16 | `kleya task list`, and every other command that asks all Nodes |
| `TASK_PROGRAM_CHARS_SHOWN` | 60 | Last column of `list` |

## What a Node can do to the caller

A Node can lie about its tasks, as it can about the output of any program. It cannot make `kleya` wait without end, except in `log --follow`, which Ctrl-C ends. `kleya` reads at most `TASKS_RUNNING_MAX` + `TASKS_KEPT_MAX` tasks of a list and, unless it follows, at most 17 MiB of each stream. More is an invalid answer (`74`). Text in `list` is [escaped](../../design-guidelines.md#text-from-other-hosts). Output is written unchanged, like that of `exec`.

---

## Assumptions and open questions

**Assumptions**

- All programs of a Node run as one user, who is one trust boundary. A program can read, change or end the tasks of others there.
- On macOS, `launchd` ends the process group of a job and not a session that has left it. This was not tried.
- In a container, a supervisor whose `kleya-noded` has ended belongs to process 1, which has to reap it.

**Decisions**

- *Name.* **Task.** *Job* is the `RemoteJob` of `kleya node apply`, *session* belongs to connections and harnesses, *run* is a request of the protocol, and *agent* would be wrong for a test run.
- *A flag and a command of its own.* **`--detach` starts, `kleya task` does the rest.** Starting needs every option of `exec` and `harness`, which a second command would repeat. The rest concerns all Nodes, so it does not fit `kleya node COMMAND HANDLE`.
- *Input from stdin only.* **No option for a file.** `< prompt.md` does the same, and an option with the text itself would show it to other users of both machines.
- *The input is sent whole.* **No connection to stdin later.** A program that asks questions needs somebody there, which is what `kleya connect` and terminal servers are for.
- *Own unit for each task.* **Not a group below `kleya-noded`.** An update would otherwise end every agent, or could not restart the service. The price is one unit file and a small process for each task.
- *Nothing restarts by itself.* **A lost task stays lost.** An agent has changed files and perhaps pushed commits. Whether it can be repeated is for the operator to say.
- *The record is on the Node.* **Not on the operator's machine.** `list` then also shows what was started before the machine was replaced, and there is nothing to keep in step. What the Node says decides about no secret.
- *A revocation ends tasks.* **On a Node that gets the notice.** `kleya node revoke` ends every program in the foreground, because all of them need a session. Without this, a program would go on with its secrets on a Node that nobody trusts any more. A hostile Node can ignore it, as before.
- *The output is not stored in the Space.* **Every member of the Space could read it**, with any secret in it. An agent that is told to write its report into a file of the workspace does this already, with the usual flush and history.

**Open questions**

- None.

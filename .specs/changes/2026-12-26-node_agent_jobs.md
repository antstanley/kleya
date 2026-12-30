# Change: Let agents on a Node go on without the caller

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, cli, with additions to core, bootstrap and the error model

`kleya node exec` and `kleya node harness` will accept `--detach`. The program then runs as a *task*: it reads its input from a file that is sent at the start, `kleya` prints the ID of the task and returns, and the program goes on if the operator's machine sleeps. `kleya task list`, `log`, `wait`, `stop`, `resume` and `remove` will show the tasks of all Nodes, follow their output, give the exit status that `exec` would have given, and give an agent a new prompt. With `--after ID` a task starts only when another one on the same Node has ended well, so that a build and the review of it need nobody in between. All of it works for every program except `resume` and the short form of the report, which know Claude Code and Codex. A task outlives a restart or update of `kleya-noded`, but not the Node. `kleya node revoke` ends the tasks of a Node that it can reach.

---

## Motivation

An agent on a Node lives only as long as the `kleya node exec` or `kleya node harness` that started it. If the laptop sleeps, the agent ends, after hours of work in the worst case. An operator who ran several agents for some days wrote scripts around Kleya for this: copy a prompt to the Node, start `claude -p` in a workspace with its credentials and author, keep the log in a file, print the final report, continue a session by its ID, and ask each Node which agents run and when they last wrote something.

Five more days with up to three Nodes added one more script: it runs agents one after the other in a workspace, first one that builds and then a new one that reviews. It runs on the operator's machine, so the chain stops when that machine sleeps, and it has to find out by itself whether an agent goes on after its connection was lost.

Another operator, on another project, ran about 24 Nodes over two days, up to seven agents at once, and came to the same scripts. Their machine had to stay awake for all that time. Three things were new. Each agent ran with `--space` and `--preset`, so tasks without them would have replaced none of the scripts. The most frequent command after the start was to continue an agent with a new prompt, mostly because a usage limit of the model provider had ended several agents at once. And AWS took back nine of the Nodes. The commits were safe in the Space each time, but the sessions of the agents were gone.

What exists does not replace those scripts:

| Way | What is missing |
|---|---|
| `kleya node terminal` | Needs Rex or another terminal server on the Node, and gives neither a log nor an exit status |
| `systemd-run` through `kleya node exec` | Closest. It gives a unit that goes on, a log and a status. But it needs root, properties of a unit such as its environment can be read by every user of the Node, the prompt needs a file that somebody removes, and nobody sees the units of all Nodes. macOS and containers do not have it |
| `tmux` or `nohup` through `kleya node exec` | It is in the control group of `kleya-noded`, so an update of `kleya-noded` ends it. There is no exit status, and `tmux` has no complete log |
| Background sessions of a harness, such as `claude --bg` | One harness only, in the same control group, and not together with `claude -p` |

Each of them also leaves out what `--space` and `--preset` do for a program in the foreground. Documentation alone would therefore only move the scripts from one operator to the next. This change keeps to what the scripts did. A task can wait for one other task, and there is no scheduler, no priority and no restart policy.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/nodes/specs/07-tasks.md` | The whole feature |
| [`nodes/README.md`](../nodes/README.md) | A row for the new page |
| [`nodes/specs/00-overview.md`](../nodes/specs/00-overview.md) | A goal and a non-goal |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Five requests; four of them work on a Node that is not ready |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | A disconnect does not end a task |
| [`core/specs/01-identity-and-enrollment.md`](../core/specs/01-identity-and-enrollment.md) and [`core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md) | A revoked Node tells `kleya-noded`, which ends the tasks |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | Unit table; who uses the right to restart a unit |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | The template installs the unit |
| [`02-cli-surface.md`](../02-cli-surface.md) | `--detach`, `kleya task`, Ctrl-C |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | A row for `kleya task`; what `kleya node revoke` says of tasks |
| [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md) | Tasks during `kleya node update` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Tasks at `kleya terminate`; tasks of a Node that is not ready |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | A row in the section "Secrets for programs" |
| [`07-error-model.md`](../07-error-model.md) | `78` (`TaskLost`) |
| [`08-testing.md`](../08-testing.md) | What the tests of tasks cover |
| [global](../canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json), [`core`](../core/specs/canonical-types.schema.json) and [`cli`](../cli/specs/canonical-types.schema.json) schemas | Fold in [Type changes](#type-changes) |

User documentation: [`docs/nodes.md`](../../docs/nodes.md) (a section "Agents that go on without you", and the unit for hosts that were set up by hand), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (exit `78`), [`docs/getting-started.md`](../../docs/getting-started.md) (one example) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (use `--detach` and `wait` for work that takes longer than a few minutes).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/07-tasks.md` (Add)

A new page with the usual header, this text, and a closing block made of the assumptions and decisions below:

> # 07 — Tasks
>
> A task is a program on a Node that goes on without the `kleya` that started it. A `RemoteJob` is something else: a document with settings and steps that `kleya node apply` runs in the foreground.
>
> ## Commands
>
> ```text
> kleya node exec HANDLE --detach [--after ID] [--memory SIZE] [--preset NAME[=VARIABLE]]... -- PROGRAM [ARG...] < INPUT
> kleya node harness HANDLE --detach [--after ID] [--space SPACE ...] [--memory SIZE] [--preset NAME[=VARIABLE]]... -- PROGRAM [ARG...] < PROMPT
> kleya task list [HANDLE...] [--json]
> kleya task log HANDLE ID [--follow]
> kleya task wait HANDLE ID
> kleya task stop HANDLE ID
> kleya task resume HANDLE ID [--preset NAME[=VARIABLE]]... < PROMPT
> kleya task remove HANDLE ID
> ```
>
> A session with an agent looks like this:
>
> ```text
> $ kleya creds approve agent
> $ kleya node harness dev --detach --space work --ws api --preset agent -- claude -p < prompt.md
> added --output-format stream-json --verbose, so that the task can be resumed
> access of node 'dev' to space 'work' ends in 24 h. To renew it: kleya space attach work --node dev --ws api
> follow: kleya task log dev 3fa91c02 --follow
> result: kleya task wait dev 3fa91c02
> 3fa91c02
> $ kleya task list
> dev    3fa91c02  running    started 2h ago  output 40s ago  work/api  claude -p
> dev    77b01d4e  ended 101  started 5h ago  output 4h ago   -         cargo test
> dev-2  c2d9e810  lost       started 1d ago  output 1d ago   work/web  codex exec -
> $ kleya task wait dev 3fa91c02 > report.md
> $ echo 'Now fix the second finding.' | kleya task resume dev 3fa91c02 --preset agent
> 9e07b5aa
> $ kleya node harness dev --detach --after 9e07b5aa --space work --ws api --preset agent -- claude -p < review.md
> e41d70c8
> $ kleya task list dev
> dev    9e07b5aa  running                 started 5m ago  output 10s ago  work/api  claude -p
> dev    e41d70c8  waiting after 9e07b5aa  asked 1m ago    -               work/api  claude -p
> ```
>
> **Start.** `--detach` takes everything that the command takes in the foreground, except `--pty` and `--ignore-readiness`, which are refused with it (`2`). The program gets the same directory, [environment](../nodes/specs/03-process-io-and-terminals.md) and memory limit, also the usual one if none is given. `kleya` reads stdin to its end, at most `TASK_INPUT_BYTES_MAX`, and sends it. If stdin is a terminal, the program gets an empty input. stdout has only the ID, once the program runs. If it cannot be started, or the Node is not ready, the command fails as in the foreground. A command that does not fit the record (`TASK_NOTE_BYTES_MAX`) is refused (`2`), and the message says to put a long prompt on stdin. Arguments of a program can be read by every user of the Node while it runs, and they stay in the record of the task until that is deleted. A prompt with anything confidential therefore belongs on stdin.
>
> **Secrets.** stdin carries the input, so nobody can answer a question there. As in the foreground, a secret of `--preset` that needs an answer is then not sent, nothing starts, and the exit is `10`. There are two ways to give an agent its login together with a prompt:
>
> - `kleya creds approve agent` before, which covers [stored secrets on Nodes that this machine has launched](../11-credentials-and-sso.md#approval-in-advance).
> - `kleya space creds sync SPACE --preset agent --node HANDLE` before, at a terminal. It works for every Node and secret. The program gets the login from the Space, and `--preset` is left out.
>
> `kleya node harness --detach` also gives the program the credentials that the Node has [for the attached Library](../nodes/specs/03-process-io-and-terminals.md#environment-of-programs), as in the foreground, and `kleya task resume` of such a task does the same. `kleya node exec --detach` does not.
>
> The ID is the first 8 hexadecimal digits of the operation ID, which `kleya` chooses. If the connection ends before the answer, the command exits `74` with `task 3fa91c02 may run on 'dev': kleya task list dev`. A start is never repeated by itself.
>
> **`--after ID`** starts the program when that task of the same Node has ended with `0`. `kleya` prints the new ID and returns at once.
>
> - **While it waits**, the task is `waiting`. Its supervisor already runs and holds the input, the environment and the secrets of `--preset`, so nothing has to be asked again, and the operator's machine can sleep. It keeps the secrets of `--preset` only until their copy ends, which for a stored secret is `SECRET_COPY_HOURS` (24) after the start. If the program has not started by then, the supervisor wipes them and the task is `lost`, because an agent without its login would only fail. Credentials for the Library that have ended are left out. A restart of the Node loses the task too. With `--space`, everything that `kleya space exec` looks up is looked up when the program starts: the access to the workspace, its credentials and the author.
> - **If the earlier task ends with another status, or is lost**, the task is `blocked`. It does not start by itself, and it is not given up either. `kleya task resume` of the earlier task moves every task that is blocked by it on to the new one, and they wait again. If the earlier task cannot be resumed, such as a build, only `stop` is left. A task whose earlier task is `blocked` is `blocked` too, so that `wait` for the last one of a chain also ends when the first one has failed. `stop` ends the waiting.
> - **At the start**, an earlier task that has already ended with `0` counts at once. One that has ended otherwise, is lost or does not exist is refused (`2`, or `3` if it does not exist), and nothing is started.
> - Several tasks can wait for the same one. Each has a supervisor and counts towards `TASKS_RUNNING_MAX`. An ID has to exist before another task can name it, so there are no circles.
>
> `0` says that the program ended well, not that the work is good. A reviewer that starts next still has to look at what is there.
>
> **`list`** asks the Nodes named, or all paired ones, `NODES_ASKED_AT_ONCE` at a time and for at most `NODES_ASKED_SECONDS` each. The columns are separated by single tabs. The last one is the program as it was typed, cut after `TASK_PROGRAM_CHARS_SHOWN` characters. If a Node does not answer, the others are printed, stderr names it with the reason, and the exit is `74`. The times are ages that the Node computes, so a clock that differs does not matter. `--json` prints one `NodeTasks` for each Node in an `items` envelope, also for a Node that did not answer.
>
> **`log`** writes what is kept of stdout and stderr to the same streams of `kleya`, unchanged. With `--follow` it goes on until the task ends or is `blocked`, and then says that on stderr. It exits `0` for a task with any status. If the connection ends, it exits `74`, and the task goes on.
>
> **`wait`** waits for the end, writes the output like `log`, and exits as `exec` would have: with the status of the program, or `77` after [memory ran out](../nodes/specs/03-process-io-and-terminals.md). It writes nothing before the end. For a harness that Kleya knows (see below), stdout has only the final report. A task that has ended can be waited for again, with the same result, until it is removed. If the connection ends, `wait` connects again for up to `TASK_WAIT_RECONNECT_SECONDS`, counted from each loss without the time in which the machine slept, and then exits `74`.
>
> **`stop`** sends `SIGTERM` to the process group of the program, after `TASK_STOP_GRACE_SECONDS` `SIGKILL`, and then ends what is left of the task, with `cgroup.kill` where there are control groups. It exits `0` once that is done, also if the task had ended before. `wait` gives the status that the program ended with, mostly `143`. A task that has not started yet has neither output nor status, so `stop` deletes it.
>
> **`remove`** deletes the output and the record of a task that has ended or is lost. For any other it is refused (`2`).
>
> `stop` of a task that has not started, and `remove`, are refused (`2`) while other tasks wait for it. The message names them.
>
> **A Node that is not ready** refuses `--detach` and `resume` (`8`). The other commands work there, because they start nothing: a task that has turned on SSH, for example, can still be read and stopped.
>
> An ID that the Node does not have exits `3`. Ctrl-C ends `log`, `wait` and `list` with `130`. It never ends a task. During `stop`, the Node completes the stop.
>
> ## Result and states
>
> | State | Meaning | `wait` |
> |---|---|---|
> | `waiting` | The earlier task of `--after` has not ended | Waits |
> | `blocked` | The earlier task has ended with another status than `0`, is lost, or is itself `blocked` | `78` (`TaskLost`), and stderr names the earlier task, its status, and the commands that go on or give up. Repeated after `resume`, it waits |
> | `running` | The program runs | Waits |
> | `ended` | The program has ended, by itself or through `stop` | Its status, or `77` |
> | `lost` | The Node shut down or restarted, or the supervisor was killed, while the program ran or the task waited, or the secrets of the task ended before its program started. `wait` gives the reason if the Node knows it. The output until then is there. Where there are control groups, no program of it runs any more. Elsewhere, on macOS and in containers, a program whose supervisor was killed can go on, and `wait` says so | `78` (`TaskLost`) |
> | `unknown` | The record was written by another revision and cannot be read | `74`, with the directory to look at |
>
> What the program started itself ends with it, such as a build daemon. Without control groups, a process that has left the process group of the program goes on.
>
> ## What a task survives
>
> | Event | The task | What the operator is told |
> |---|---|---|
> | The operator's machine sleeps or loses its network | Goes on | `wait` connects again. `log --follow` exits `74` |
> | Restart, crash or update of `kleya-noded` or `kleyad` | Goes on | The same |
> | Restart or update of `kleya-noded` while the task is `waiting` or `blocked` | Goes on waiting, and starts when it is its turn | Nothing |
> | `kleyad.service` is stopped, and started later. A restart is something else | Goes on. systemd then deletes the runtime directory with the socket of the task, so `kleya task stop` fails | `list` and `log` work. `stop` exits `74` and names the command that ends the task on the Node |
> | Reboot of the Node | Is lost, also if it was waiting, and is not started again. `resume` can continue the session of an agent if the disk was kept | `lost`, `78` |
> | The Node is terminated, also a spot instance that AWS takes back | Is lost with its output and the sessions of the harness | The Node does not answer (`74`). Files that were stored in a Space are there |
> | `kleya node revoke`, and the Node gets the notice | Is ended, like every program in the foreground, and its secrets with it | Nothing, because nobody can ask the Node any more. Commits and edits that were stored in a Space are there |
> | `kleya node revoke`, and the Node does not get the notice (`76`), or is hostile | Goes on with the secrets that it has | stderr says that tasks may go on. Only the issuer of a secret can end it, and only the provider the Node |
> | The disk is full | Goes on. New output is dropped | `log` and `wait` say on stderr how much is missing |
>
> An agent that must leave something behind when its Node goes writes its report into the workspace and commits.
>
> ## Workspace and credentials
>
> With `--space`, the program is started through `kleya space exec --no-watch`, like in the foreground, and so gets the author, the signing and the credentials of the Space.
>
> - **Access ends or is revoked.** The mount is then taken away, and the program gets errors from its files. The task is not stopped, and keeps the secrets that it was given. Attaching the workspace again before that time renews the access without an interruption. `--detach` says when it ends.
> - **The network fails for a while.** A paused workspace is read-only until the lease is renewed. The program goes on.
> - **Another host takes the workspace.** It is fenced and does not come back. Writes of the program fail from then on, and it goes on until it ends or `kleya task stop` ends it. This is what a harness in the foreground does too.
> - **A secret of `--preset` ends.** Kleya cannot replace a value in a running program. The harness reports the failed login in its own way and ends. `resume` with `--preset`, or after a new `kleya space creds sync`, continues with a new one. The record has no name of a secret.
>
> ## What needs knowledge of a harness
>
> Starting, listing, following, waiting and stopping work for every program. Two things need to know the harness, and `kleya` has that knowledge, not the Node:
>
> | | Claude Code | Codex | Every other program |
> |---|---|---|---|
> | Recognised by | Program `claude` with `-p` or `--print` | Program `codex` with `exec` | |
> | Added at the start, unless the command names a format | `--output-format stream-json --verbose` | `--json` | Nothing |
> | Session ID in the output | `session_id` | `thread_id` of `thread.started` | None |
> | stdout of `wait` | Text of the `result` messages | Text of the last `agent_message` | Everything |
> | Program of `resume` | The recorded one without `--resume`, `-r`, `--continue`, `-c`, `--session-id` and `--fork-session` and their values, with `--resume <ID>` | The recorded one with `resume <ID> -` after its options, in place of a last `-` | `resume` is refused (`2`) |
>
> `kleya` puts its options directly behind `claude` or `codex exec`, where no other option can take them for its value.
>
> If the output has no report in this form, for example because the harness failed at once or has changed its format, `wait` says so on stderr and writes the whole stdout. A report is therefore never missing silently.
>
> **`resume`** starts a new task with its own ID, in the same directory or workspace and with the same memory limit. A workspace has to be attached and mounted, which `resume` does not do. The session of the harness goes on in it. It is refused (`2`) if the task still runs, if another task that runs has continued the same session, if stdin is a terminal or empty, if the first task got no input, because its prompt is then among the arguments and would be sent again, or if the output has no session ID. If the first command had a prompt among its arguments and an input too, both are sent again, because `kleya` cannot tell a prompt from the value of an option. The documentation shows prompts on stdin only. It works on the same Node only, since the harness keeps its sessions there, and not after `remove`.
>
> Tasks that are `blocked` by the first one wait for the new one from then on, and `kleya` names them on stderr. Those that wait for a task which has itself to be continued twice follow each time.
>
> The Node supplies the recorded program and workspace, so `resume` sends only secrets that its command line names. Its stdin is never a terminal, so each of them needs an approval. If the workspace has `required_presets` that are not named, it is refused (`2`) and lists them. A Node could otherwise ask for the secrets of another workspace by changing the record.
>
> ## Running a task
>
> Each task has a supervisor, `kleya-noded task <ID>`, which holds the pipes of the program, writes the output, waits for the end and records it. Where systemd runs `kleya-noded`, the supervisor is the unit `kleya-taskd@<ID>.service`:
>
> ```text
> kleya.slice                      MemoryMax=85%
> ├── kleya-noded.service          sessions
> └── kleya-taskd@3fa91c02.service
>     ├── daemon                   the supervisor
>     └── session-<op-ID>          the program, memory.max=80% of kleya.slice, or its own limit
> ```
>
> The unit runs as the user of `kleya-noded.service`. `kleya-noded` starts it with `systemctl restart`, in the way in which [`kleyad` restarts units](../core/specs/04-supervision-and-updates.md#rights-to-control-units), for which the [restart rule](../05-bootstrap-rendering.md#restart-rule) gives the right already. A program of the same user could always do the same, and gains nothing by it: an ID without a waiting start ends at once. The unit is separate because everything in the group of `kleya-noded` ends when that service restarts. If `kleya-noded` runs under systemd and the unit is not installed, `--detach` is refused (`2`) with the command from the documentation. Without systemd, on macOS and in containers, `kleya-noded` starts the supervisor itself, in a session (`setsid`) of its own.
>
> **Start.** `kleya-noded` creates `tasks/<ID>/` in its state directory and refuses an ID that exists. The supervisor listens on a socket below the [runtime directory](../core/specs/03-capability-bus-ipc.md#socket-layout-and-peer-security), whose path is short enough on every platform. `kleya-noded` checks that it is the same user, and sends the directory of the task, arguments, environment, input and memory limit through it, and with `--after` the end of the secrets, which matters only to a task that waits. Secrets are therefore in no file, argument or unit property. The supervisor writes the input to a file, opens it as stdin of the program and removes its name before the program starts. A start that takes longer than `TASK_START_SECONDS` is undone and has failed. The same socket later takes the request to stop.
>
> **Waiting.** The supervisor of a task with `--after` waits for the lock on the record of the earlier task, which is free once that one has ended or was lost, and then reads its result. It needs neither `kleya-noded` nor polling for that. When it is `blocked`, it goes on listening on its socket. When a `task-start` has `continues`, `kleya-noded` starts that task first and then tells every supervisor that waits for the earlier one about it, also one that has not noticed the end yet. If the start fails, they stay as they are. `TASK_START_SECONDS` counts from the moment at which the program is started.
>
> **Record.** `tasks/<ID>/` has mode `0700` and its files `0600`: the record, the output and, at the end, the result, written with a rename. The supervisor holds a lock on the record while it lives. The file for the result gets its full size before the program starts, so that a full disk cannot turn an ended task into a lost one. No lock and no result means `lost`. A supervisor that gives up before the program has run, or is told to end by systemd, writes `lost` and the reason as the result. The record has a format number, which also counts for the messages on the socket. After an update that changes it, a task of the earlier one is `unknown` and goes on. `stop` then fails (`74`) and names what ends it by hand: `sudo systemctl stop` with its unit, or `kill` with the process ID of its supervisor, which then ends the program and records that. A signal to the process group of the program alone would leave out what has left that group.
>
> **Output.** For each of stdout and stderr, the first `TASK_LOG_HEAD_BYTES` are kept, with the session ID, and at least the last `TASK_LOG_SEGMENT_BYTES`, with the report. What was between them is dropped, and `log` and `wait` say on stderr how much. The output can contain secrets that the program printed. Every program of the same user on the Node can read it, also another task, as it can read the input and the environment of the program itself. Tasks that must not see each other need Nodes of their own. From outside, only the paired controller of the Node can read it, and no other host of a Space. After a new pairing that is the new controller, which could read the files anyway. Kleya copies it nowhere.
>
> **Lifetime.** An ended or lost task is deleted after `TASK_KEEP_DAYS`, or earlier if there are more than `TASKS_KEPT_MAX`, the oldest first. One for which another waits is kept. This happens when a task starts and when `kleya-noded` starts.
>
> ## Limits
>
> | Constant | Value | Meaning |
> |---|---|---|
> | `TASK_INPUT_BYTES_MAX` | 1,048,576 | Input of a task. More is refused (`2`) before anything is sent |
> | `TASK_NOTE_BYTES_MAX` | 16,384 | Record of the command that `kleya` leaves for `list` and `resume` |
> | `TASKS_RUNNING_MAX` | 32 | Tasks on a Node that run, wait or are blocked. A further one is refused (`2`) |
> | `TASKS_KEPT_MAX` | 64 | Ended and lost tasks that are kept |
> | `TASK_KEEP_DAYS` | 7 | How long they are kept |
> | `TASK_LOG_HEAD_BYTES` | 1,048,576 | Beginning of a stream |
> | `TASK_LOG_SEGMENT_BYTES` | 8,388,608 | One of two parts of its end. A task needs at most 34 MiB, and all of them 3.2 GiB |
> | `TASK_START_SECONDS` | 20 | Until the program runs |
> | `TASK_STOP_GRACE_SECONDS` | 10 | From `SIGTERM` to `SIGKILL` |
> | `NODES_ASKED_SECONDS`, `NODES_ASKED_AT_ONCE` | 15, 16 | `kleya task list`, and every other command that asks all Nodes |
> | `TASK_WAIT_RECONNECT_SECONDS` | 300 | Attempts of `wait` after a loss |
> | `TASK_PROGRAM_CHARS_SHOWN` | 60 | Last column of `list` |
>
> ## What a Node can do to the caller
>
> A Node can lie about its tasks, as it can about the output of any program. It cannot make `kleya` wait without end, except in `wait` and `log --follow`, which Ctrl-C ends. `kleya` reads at most `TASKS_RUNNING_MAX` + `TASKS_KEPT_MAX` tasks of a list and, unless it follows, at most 17 MiB of each stream. More is an invalid answer (`74`). Text in `list` is [escaped](../design-guidelines.md#text-from-other-hosts). Output and reports are written unchanged, like those of `exec`.

### `.specs/nodes/README.md` → Kleya Nodes (`kleya-noded` and `node-provider/v1`) specifications (Add)

> | `specs/07-tasks.md` | Programs that go on without the caller: start, output, result, stop, and sessions of harnesses |

### `.specs/nodes/specs/00-overview.md` → Goals (Add)

> - Run programs, coding agents above all, that go on without the controller and whose output and result can be read later.

### `.specs/nodes/specs/00-overview.md` → Non-goals (Add)

> - Scheduling, priorities, dependencies on more than one task or on another Node, and automatic restarts of tasks, and keeping their output longer than the Node.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Stream roles and control framing (`kleya/node/1`) (Modify)

Current text:

> `terminal`, `fetch`, `store`, `library-attach`, `library-detach`, or `library-status`)

Becomes:

> `terminal`, `fetch`, `store`, `library-attach`, `library-detach`, `library-status`, `task-start`, `task-list`, `task-log`, `task-stop`, or `task-remove`)

And after the paragraph on validation:

> **Tasks.** `task-start` announces the input of the program as a payload and begins when its `INPUT` stream arrives. The answer is `finished` with status 0 once the program runs or, with `after`, once the supervisor waits. `continues` names the task whose session goes on, and moves the tasks that it blocks. `task-list` is answered with one `task` frame for each task and then `finished`. `task-log` is answered with one `task` frame, the streams `OUTPUT` and `STDERR`, a second `task` frame and `finished`. Its `until` says when: `now` sends what is there, `follow` also what comes until the end, and `end` sends nothing before the task has ended. Both also end when the task is `blocked`. `task-stop` and `task-remove` are answered with `finished`. A task that does not exist is `invalid` with the reason `no such task`, which `kleya` turns into `3`. None of the last four changes something when it is repeated, so they are not recorded in the replay ring. `task-start` is recorded when its `INPUT` stream arrives. `credentials` and `library_env` in it mean the same as in `run`. The other four carry `ignore_readiness` in their `Start`.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

> unless that frame is a `Start` with `ignore_readiness` and a `Run` or `Shell` request.

Becomes:

> unless that frame is a `Start` with `ignore_readiness` and a `Run`, `Shell`, `task-list`, `task-log`, `task-stop` or `task-remove` request.

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Pipe and PTY rules (Modify)

Current text:

> then sends `SIGKILL` and reaps remaining group members, cancelling pending job steps.

Becomes:

> then sends `SIGKILL` and reaps remaining group members, cancelling pending job steps. A program that was started with `--detach` belongs to no session and goes on.

### `.specs/core/specs/01-identity-and-enrollment.md` → Revocation (Modify)

Current text:

> `CoreFrame::Revoke` stores `state = "revoked"` in `binding.json` and closes every other session with that controller, including other `kleya/core/1` sessions.

Becomes:

> `CoreFrame::Revoke` stores `state = "revoked"` in `binding.json`, closes every other session with that controller, including other `kleya/core/1` sessions, and tells every capability with the policy `paired-controller-only` (`ControllerRevoked`). `kleya-noded` then ends all [tasks](../nodes/specs/07-tasks.md) like `kleya task stop`, also one that is just starting, and deletes no output. Another one can only be started after a new pairing. The reply does not wait for that.

### `.specs/core/specs/03-capability-bus-ipc.md` → Control framing and stream-claim protocol (Add)

A bullet after `RevokeHost`:

> - `ControllerRevoked` — a notification of `kleyad` on a Node to each registered capability with the policy `paired-controller-only`: this host's controller has revoked it. It has no fields and gets no answer. `kleyad` also sends it directly after the `Ok` to such a registration while `binding.json` is `revoked`, so a capability that was stopped learns it too. Other capabilities never get it, and so need no new build.

### `.specs/cli/specs/01-command-tree.md` → Node revocation (Modify)

Current text:

> For `76`, stderr gives the reason, says that this host no longer trusts the Node, and names the command to repeat.

Becomes:

> For `76`, stderr gives the reason, says that this host no longer trusts the Node, that [tasks](../nodes/specs/07-tasks.md) there may go on with the secrets that they have, and names the command to repeat.

### `.specs/core/specs/04-supervision-and-updates.md` → Rights to control units (Add)

A paragraph after the list:

> `kleya-noded` uses the same sudo rule for one purpose, to start the unit of a [task](../nodes/specs/07-tasks.md). `kleya-noded.service` must therefore not set `NoNewPrivileges` either. It never restarts another unit.

### `.specs/core/specs/04-supervision-and-updates.md` → Independent unit topology (Add)

A row of the unit table:

> | `kleya-taskd@<id>.service` | `/opt/kleya/bin/kleya-noded` with `task --system-node <id>` | One for each task, never enabled. `kleya-noded` starts it. `User=` that of `kleya-noded.service`, `Slice=kleya.slice`, `Delegate=memory`, `OOMPolicy=continue`, `KillMode=mixed`, `TimeoutStopSec=15s`, `CollectMode=inactive-or-failed`, no `Restart`. Survives restarts and updates of `kleyad` and `kleya-noded` |

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> No instance of the template is enabled:

Becomes:

> The template unit `kleya-taskd@.service` (`ExecStart=/opt/kleya/bin/kleya-noded task --system-node %i`) is always installed, for programs that go on without the caller. No instance of either template is enabled:

### `.specs/05-bootstrap-rendering.md` → Restart rule (Modify)

Current text:

> It keeps restarts working where that right is removed, and it documents the only one that `kleyad` uses.

Becomes:

> It keeps restarts working where that right is removed, and it documents the only one that `kleyad` and `kleya-noded` use.

### `.specs/02-cli-surface.md` → Subcommands (Add)

Two lines of the command block:

> ```text
> kleya task list [HANDLE...] [--json]
> kleya task <log [--follow] | wait | stop | resume [--preset NAME[=VARIABLE]]... | remove> HANDLE ID
> ```

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Add)

> - `kleya node exec` and `kleya node harness` accept `--detach`. The program then goes on as a task without `kleya`, reads what `kleya` got on stdin, and stdout has only its ID. `kleya task` lists tasks, shows and awaits their output and result, stops and removes them, and gives an agent a new prompt.

### `.specs/02-cli-surface.md` → SIGINT handling (Add)

> SIGINT during `kleya task log`, `wait` or `list` ends the command with `130` and changes nothing on the Node. A task goes on until it ends or `kleya task stop` ends it. SIGINT during the start with `--detach` exits `130` and names the ID if the task may already run.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

> | **Tasks** | `kleya task list\|log\|wait\|stop\|resume\|remove` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |

### `.specs/cli/specs/02-capability-lifecycle.md` → Local and remote lifecycle operations (Modify)

Current text:

> Restarting `kleyad` ends open sessions on the Node. Mounted Spaces keep running.

Becomes:

> Restarting `kleyad` ends open sessions on the Node. Mounted Spaces and tasks keep running. A task keeps the supervisor of the revision that started it.

### `.specs/06-launch-and-connect.md` → Commands on a Node that is not ready (Modify)

Current text:

> Every command that opens a `kleya/node/1` session fails with `CloudInitFailed` (8) and `the Node is not ready: <reason>`.

Becomes:

> Every command that opens a `kleya/node/1` session fails with `CloudInitFailed` (8) and `the Node is not ready: <reason>`, except for `kleya task list`, `log`, `wait`, `stop` and `remove`, which start nothing.

### `.specs/06-launch-and-connect.md` → Terminate (Modify)

Current text:

> SIGINT at this question declines it (`10`).

Becomes:

> Before that, it asks a `paired` Node that has not ended for its tasks, for at most `TERMINATE_TASKS_TIMEOUT_SECONDS` (5), and names on stderr those that run, wait or are blocked, or says that the Node did not answer. With `--yes` it names them and goes on. SIGINT at this question declines it (`10`). After a yes, all tasks are stopped at the same time, like with `kleya task stop`, so that they do not keep a Space busy in step 2. One that cannot be stopped does not hold up the command. If the Node is then not terminated, because step 3 was declined, the stopped tasks stay ended with their output, and stderr names them and `kleya task resume`.

The question then looks like this:

> ```text
> these tasks run on 'dev' and will be ended, and their output will be deleted:
>   3fa91c02  started 2h ago  work/api  claude -p
> terminate 'dev' (i-0123456789abcdef0)? [y/N]
> ```

### `.specs/11-credentials-and-sso.md` → Secrets for programs (Add)

This section is added by [Start an agent on a Node in one step](2026-12-26-node_agents.md). A row of its first table, and `task-start` in the list of requests that name a packet:

> | `kleya node exec --detach`, `kleya node harness --detach`, `kleya task resume` | The program, for as long as it runs. The supervisor of the task forgets the values once it has started the program, or when their copy ends. `kleya task resume` does not add `required_presets` by itself and is refused if one is not named |

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> | 78 | `TaskLost` | A task has no result: the Node shut down or restarted, or the supervisor of the task was killed, while it ran or waited, the secrets of a task ended while it waited, or the task that it waits for did not end with `0` |

### `.specs/08-testing.md` → Regression coverage (Add)

> - Run [tasks](../nodes/specs/07-tasks.md) over real loopback daemons: one that outlives `kleya`, `kleyad` and `kleya-noded`; chains with `--after`; the end of tasks at a revocation; output beyond its limits; and a supervisor that is killed. No test waits for a secret or a day to pass: the clock is an argument.

### `.specs/07-error-model.md` → Assumptions and open questions (Add)

> - *Dedicated exit code `78` (`TaskLost`).* **Distinguish work that was cut off from a program that failed and from a Node that does not answer.** After `78` on a Node with control groups it is certain that the program does not run, so a script can start or resume it. After `74` it may still run. On macOS and in a container, `78` can mean both if somebody killed the supervisor, and the message says so.

---

## Type changes

The global schema: `ExitCode` gets `78`, and `Error` gets the variant `TaskLost` with `id` (a `TaskId`) and `reason` (a string).

[`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) gets the definitions below. `MemorySize` and `MemoryShortage` come from [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md). The two definitions with a `$comment` are variants, not definitions of their own:

```json
{
  "$defs": {
    "TaskId": { "type": "string", "pattern": "^[0-9a-f]{8}$" },
    "TaskNote": {
      "description": "Written and read by kleya. kleya-noded only stores it. At most 16384 bytes.",
      "type": "object",
      "additionalProperties": false,
      "required": ["argv"],
      "properties": {
        "argv": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv", "description": "The program as it was typed." },
        "space": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" },
        "ws": { "type": "string", "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$" },
        "memory": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/MemorySize" },
        "session": { "type": "string", "pattern": "^[A-Za-z0-9-]{1,64}$", "description": "Session that this task continues." },
        "input": { "type": "boolean", "description": "Whether the program got an input that is not empty." },
        "harness": { "type": "boolean", "description": "Whether kleya node harness started it, so that resume asks for the credentials of the Library again." }
      },
      "dependentRequired": { "space": ["ws"], "ws": ["space"] }
    },
    "TaskOutput": {
      "type": "object",
      "additionalProperties": false,
      "required": ["bytes", "dropped"],
      "properties": {
        "bytes": { "type": "integer", "minimum": 0, "description": "All that the program wrote." },
        "dropped": { "type": "integer", "minimum": 0, "description": "What is not kept of it." }
      }
    },
    "TaskStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "state"],
      "properties": {
        "id": { "$ref": "#/$defs/TaskId" },
        "state": { "enum": ["waiting", "blocked", "running", "ended", "lost", "unknown"] },
        "after": { "$ref": "#/$defs/TaskId", "description": "The task that this one waited or waits for. Always there with waiting and blocked." },
        "status": { "type": "integer", "description": "Only with ended." },
        "reason": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason", "description": "Only with lost, if it is known." },
        "memory": { "$ref": "#/$defs/MemoryShortage" },
        "started_seconds_ago": { "type": "integer", "minimum": 0, "description": "Since the program started or, if it has not, since the task was asked for." },
        "output_seconds_ago": { "type": "integer", "minimum": 0, "description": "Absent if the program has written nothing." },
        "stdout": { "$ref": "#/$defs/TaskOutput" },
        "stderr": { "$ref": "#/$defs/TaskOutput" },
        "note": { "$ref": "#/$defs/TaskNote" }
      },
      "allOf": [
        {
          "if": { "properties": { "state": { "const": "unknown" } } },
          "else": { "required": ["started_seconds_ago", "stdout", "stderr", "note"] }
        },
        {
          "if": { "properties": { "state": { "enum": ["waiting", "blocked"] } } },
          "then": { "required": ["after"] }
        }
      ]
    },
    "NodeRequestTasks": {
      "$comment": "Variants in NodeRequest.oneOf.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "argv", "input", "note"],
          "properties": {
            "kind": { "const": "task-start" },
            "argv": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv", "description": "The program as it is run, for example through kleya space exec." },
            "input": { "$ref": "#/$defs/Payload" },
            "memory": { "anyOf": [{ "type": "null" }, { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/MemorySize" }] },
            "after": { "$ref": "#/$defs/TaskId", "description": "Start only when this task has ended with 0." },
            "continues": { "$ref": "#/$defs/TaskId", "description": "The task that resume continues." },
            "credentials": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/RunCredentialsId" }] },
            "library_env": { "type": "boolean", "default": false, "description": "As in run." },
            "note": { "$ref": "#/$defs/TaskNote" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "task-list" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "task", "until"],
          "properties": { "kind": { "const": "task-log" }, "task": { "$ref": "#/$defs/TaskId" }, "until": { "enum": ["now", "follow", "end"] } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "task"],
          "properties": { "kind": { "enum": ["task-stop", "task-remove"] }, "task": { "$ref": "#/$defs/TaskId" } }
        }
      ]
    },
    "NodeFrameTask": {
      "$comment": "A variant in NodeFrame.oneOf.",
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "task"],
      "properties": { "kind": { "const": "task" }, "task": { "$ref": "#/$defs/TaskStatus" } }
    }
  }
}
```

`RunCredentialsId`, and `credentials` and `library_env` of `run`, are on `main`. The description of `ignore_readiness` in `start` names the four requests too.

In [`core/specs/canonical-types.schema.json`](../core/specs/canonical-types.schema.json), `BusResponse` gets a variant:

```json
{ "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "controller-revoked" } } }
```

[`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) gets `NodeTasks`, the item of `kleya task list --json`. It has either `tasks` or `error`:

```json
{
  "$defs": {
    "NodeTasks": {
      "type": "object",
      "additionalProperties": false,
      "required": ["node", "host_id"],
      "properties": {
        "node": { "type": "string" },
        "host_id": { "type": "string" },
        "tasks": { "type": "array", "maxItems": 96, "items": { "$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/TaskStatus" } },
        "error": { "type": "string" }
      },
      "oneOf": [{ "required": ["tasks"] }, { "required": ["error"] }]
    }
  }
}
```

---

## Implementation notes

### What was tried and read

- **Own unit.** On systemd 252, a service with `Delegate=` and `KillMode=process` whose programs outlived its main process could not be started again (`219/CGROUP`). Leaving tasks in the group of `kleya-noded.service` is therefore not possible on Amazon Linux 2023. The trial is described in [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md#what-was-tried).
- **Restart rule.** Its expression matches `kleya-taskd@3fa91c02.service`, and `systemctl restart` starts a unit that does not run. Stopping needs no right, because the supervisor ends the program itself.
- **Claude Code 2.1.358.** `claude -p` reads the prompt from stdin. `stream-json` needs `--verbose`. Each line has `session_id`, `--resume <ID>` keeps the ID, and there can be several `result` messages.
- **Codex**, from its source on 2026-12-26 and not by running it: `codex exec --json` begins with `thread.started`, whose `thread_id` can be used to resume, and `codex exec resume <ID> -` reads the prompt from stdin.

### Pull requests

1. **Start, `list`, `log`, `stop`, `remove`.** The supervisor, the unit, the protocol, `ControllerRevoked`, and `--detach` for `exec` and `harness` without `--space`, with the credentials of the Library. Replaces `nohup` for any program. The end of tasks at a revocation is not left for later, because until then `kleya node revoke` would leave programs running that it ends today.
2. **`wait` and `78`.** Replaces the scripts that poll.
3. **`--space` and `--preset`.** The packet of secrets in `task-start`, the note on when access ends. Until then `--detach` with them is refused (`2`).
4. **Harnesses.** The table above in one module of `kleya-cli`, the report in `wait`, and `resume`.
5. **`--after`**, with `waiting`, `blocked`, and `continues` of `resume`. Replaces the script that runs agents one after the other.
6. **`kleya terminate`.**

Pull requests 1 to 4 belong in the same release. An agent in a Space with a stored secret, whose session can be continued, is what the scripts are for, and it needs all four.

- `crates/node-daemon/src/task.rs` has the supervisor and `tasks.rs` what `kleya-noded` does with the directory. The supervisor uses the helper and `groups.rs` of the other change spec, and one Tokio thread. Its session comes from `rustix::process::setsid`, which is safe to call.
- In a container, a supervisor whose `kleya-noded` has ended belongs to process 1, which has to reap it. `docs/nodes.md` says so.
- On `SIGTERM` that did not come through the socket, which is how systemd stops the unit at a shutdown, the supervisor ends the program and records `lost`. `TimeoutStopSec` is longer than the grace period, which a test compares.
- If writing the output fails, the supervisor goes on reading the pipes and counts what it drops, so that the program does not block.
- `kleya` appends its additions for a harness to `argv` of the request and not to the note.
- The credentials that a waiting task holds are those that `kleya-noded` had at its start. `kleya library creds revoke` does not reach them, as it does not reach a program that runs.
- `limits.rs` of `kleya-core` holds the constants. Compile-time assertions: a note and its frame fit `FRAME_MAX`, the head and segments of a stream give the 17 MiB that `kleya` accepts, the grace period is shorter than the wait of `kleya` for `stop`, and `TASKS_RUNNING_MAX` is not more than `TASKS_KEPT_MAX`, so that the tasks for which others wait never fill all places.

### Tests

- Each constant at `limit - 1`, `limit` and `limit + 1`: input, note, running and kept tasks, days, head and segment, and the number of tasks and bytes that `kleya` accepts from a fake Node. 16, 17 and 33 Nodes for `list`.
- With real loopback daemons: a task outlives the end of `kleya`, a kill of `kleyad`, and a kill and an update of `kleya-noded`; `wait` across a restart gives output and status once; statuses 0, 1, 137 and 143; a program that is not found starts no task; two starts with one ID start one program.
- A supervisor that is killed gives `lost` and `78`, and so does `SIGTERM` to it. After `stop`, no process of the task is left, also none that has left its process group where there are control groups.
- `--after`: an earlier task that ends with 0, 1 and 143, that is lost, that has ended before the start in each of these ways, and that does not exist. Two tasks wait for one, and three in a row. The earlier task ends in the moment in which the later one is asked for. `kleya-noded` is stopped while the earlier task ends, and the later one starts all the same. `resume` of the earlier one moves two blocked tasks, twice in a row. `stop` and `remove` of a task for which another waits are refused. 31, 32 and 33 tasks that run or wait. A waiting task leaves no secret in a file, and after `stop` no process and no record. Three in a row, of which the first fails: `wait` for the last one gives `78`, and after `resume` of the first all go on. The copy of a secret ends one second before, at and after the start of the program.
- `--preset` with an input: without an approval nothing starts (`10`), with one the program has the value. The program of `harness` has the credentials of the Library, also after `resume`, and that of `exec` does not.
- On a Node that is not ready, `list`, `log`, `wait`, `stop` and `remove` work, and `--detach` gives `8`.
- Secrets and input appear in no file, argument or unit property while the program runs. Files have mode `0600`.
- A full disk, on a small file system of the test: the program goes on, `dropped` is right, and `wait` has the status.
- A Node that never answers, sends no end of a stream, sends too many tasks or bytes, or puts control characters in a note. Ctrl-C ends each command within a second.
- `list` with one Node that answers and one that does not: both outputs, exit `74`, and valid `--json`.
- Recorded output of both harnesses: one and several results, a failure, no report, a line that is cut, a changed format; the program of `resume` for each option in the table. A Node that names another Space in the note gets no secret that the command line does not name.
- A workspace that is paused, one that is fenced and the end of a grant each leave the task running, with writes that fail.
- `kleya node revoke` with a running task: it ends, also if `kleya-noded` was stopped at the time and starts later, and a start that arrives afterwards is refused. A Node that is not reached gives `76` with the sentence on tasks. `kleya-spaced` never gets `ControllerRevoked`.
- `terminate` with a running task, with `--yes`, with a yes and then a no in step 3, with a Node that does not answer, and with a no, after which the task still runs.
- [`tools/library-harness-check/`](../../tools/library-harness-check/README.md) gets a step that starts, awaits and resumes a real session of each harness on a throwaway Node. `docs/e2e-aws.md` gets a reboot with a running task.

---

## Merge plan

1. Create `07-tasks.md`, add it to the specification map of `AGENTS.md`, apply each block to its page, and set the date of each page to that of the merge.
2. Fold the Type changes into the four schemas. The definitions with a `$comment` become variants.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and update `.specs/README.md`.

- **Memory.** The slice, the helper and `MemoryShortage` come from [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md) and are on `main`.
- **Secrets.** `--preset` for one program comes from [Start an agent on a Node in one step](2026-12-26-node_agents.md) and is on `main`. That spec owns the presets, approvals and the author. This one adds only a request that uses them. `required_presets` of that spec is not built yet. If this change is merged first, the sentences on it in `07-tasks.md` and in the row of "Secrets for programs" are left out, and that change adds them with the refusal in `resume`.
- **Many Nodes at once.** The lock for each Node in `kleyad`, `NODES_ASKED_AT_ONCE` and `NODES_ASKED_SECONDS` come from [See the state of all Nodes at once](2026-12-26-node_health.md) and are on `main`.
- [Library](merged/2026-12-26-node_library.md) has its page `06-library.md`. Stream role 9 and the variables for programs are on `main`. Tasks add no role, and get those variables like `run`.
- [More AWS compute backends](2026-12-26-aws_compute_backends.md): Nodes without systemd start the supervisor themselves. The end of a container ends its tasks, like a terminated Node.

---

## Assumptions and open questions

**Assumptions**

- All programs of a Node run as one user, who is one trust boundary. A program can read, change or end the tasks of others there.
- The harnesses keep their sessions in the home directory of the Node. [Claude Code](https://code.claude.com/docs/en/headless) finds a session by its ID from any directory. [Codex](https://learn.chatgpt.com/docs/non-interactive-mode) uses the working directory and sandbox of the session again.
- On macOS, `launchd` ends the process group of a job and not a session that has left it. This was not tried.
- [See the state of all Nodes at once](2026-12-26-node_health.md) counts tasks with the state `running` and shows access that ends soon. `kleya task list` shows neither disk nor memory nor the end of access.

**Decisions**

- *Name.* **Task.** *Job* is the `RemoteJob` of `kleya node apply`, *session* belongs to connections and harnesses, *run* is a request of the protocol, and *agent* would be wrong for a test run.
- *A flag and a command of its own.* **`--detach` starts, `kleya task` does the rest.** Starting needs every option of `exec` and `harness`, which a second command would repeat. The rest concerns all Nodes, so it does not fit `kleya node COMMAND HANDLE`.
- *The copy of a secret ends while a task waits.* **The task is lost.** Kleya keeps no copy of a stored secret in a daemon for longer than a day unless a person says so. A blocked task could otherwise hold one for weeks.
- *Input from stdin only.* **No option for a file.** `< prompt.md` does the same, and an option with the text itself would show it to other users of both machines.
- *The input is sent whole.* **No connection to stdin later.** A program that asks questions needs somebody there, which is what `kleya connect` and terminal servers are for.
- *Own unit for each task.* **Not a group below `kleya-noded`.** An update would otherwise end every agent, or could not restart the service. The price is one unit file and a small process for each task.
- *`wait` prints at the end.* **Not while the program runs.** It can then connect again without printing something twice. `log --follow` is for watching.
- *One task after another.* **`--after` with one ID on the same Node.** Building and then reviewing with a new agent is what the scripts did most. A task that waits on the Node goes on while the operator's machine sleeps, which a loop around `kleya task wait` does not. Anything with more than one condition, or on several Nodes, stays a script around `wait`.
- *A task that is blocked stays.* **It is neither dropped nor started.** An agent that failed is often continued, for example when the account has reached its limit for some hours. Dropping what comes after it would lose the prompt and mean starting the chain again by hand.
- *No limit on the number of agents.* **`--after` is the limit.** Whoever wants two agents at a time on a Node starts two chains.
- *An agent that has reached the limit of its account is not resumed by itself.* **`wait` gives the status and the report, and the operator resumes.** Each harness says this in its own words and changes them, and guessing wrong would spend the account's next hours on work that nobody asked for.
- *Nothing restarts by itself.* **A lost task stays lost.** An agent has changed files and perhaps pushed commits. Whether it can be repeated is for the operator to say.
- *The record is on the Node.* **Not on the operator's machine.** `list` then also shows what was started before the machine was replaced, and there is nothing to keep in step. What the Node says decides about no secret.
- *A lost workspace does not stop a task.* **`--no-watch`, as in the foreground.** Hours of work are worth more than an early error, and writes to a paused or fenced workspace fail without harm. An option that stops the program only for a fenced workspace would be one more thing to build and explain.
- *A revocation ends tasks.* **On a Node that gets the notice.** `kleya node revoke` ends every program today, because all of them need a session. Without this, a program would go on with its secrets on a Node that nobody trusts any more. A hostile Node can ignore it, as before.
- *`terminate --yes` ends running tasks.* **It names them and goes on.** `--yes` means that nobody is there to answer. Edits in a Space are still protected by the second question.
- *Two harnesses.* **Claude Code and Codex.** These are the ones that a launched Node will have. Everything else works for the others too.
- *The output is not stored in the Space.* **Not the report either.** Every member of the Space could read it, with any secret in it. An agent that is told to write its report into the workspace does this already, with the usual flush and history.
- *Other harnesses.* **A report and `resume` when somebody needs one.** It takes a row in the table and a recorded session as its test.

- *The session of a harness stays on the Node.* **It is not copied into the Space or to the operator.** It holds everything that the agent has read, which can include secrets, and a harness keeps it in a form of its own that changes. What has to outlive the Node goes into the workspace: commits, and a report that the agent writes as it goes. The documentation says so where it shows `--detach`.

- *No question on `/dev/tty`.* **`--preset` asks only if stdin is a terminal, as today.** A prompt on stdin and a secret without an approval exclude each other, also in the foreground. A question on `/dev/tty` would change [Secrets for programs](../11-credentials-and-sso.md#secrets-for-programs) for every command. The approval covers Nodes that this machine has launched, and `kleya space creds sync` the others.

**Open questions**

- None.

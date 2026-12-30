# Change: Let agents on a Node go on without the caller

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, cli, with additions to core, bootstrap and the error model

`kleya node exec` and `kleya node harness` will accept `--detach`. The program then runs as a *task*: it reads its input from a file that is sent at the start, `kleya` prints the ID of the task and returns, and the program goes on if the operator's machine sleeps. `kleya task list`, `log`, `wait`, `stop`, `resume` and `remove` will show the tasks of all Nodes, follow their output, give the exit status that `exec` would have given, and give an agent a new prompt. With `--after ID` a task starts only when another one on the same Node has ended well, so that a build and the review of it need nobody in between. All of it works for every program except `resume` and the short form of the report, which know Claude Code and Codex. A task outlives a restart or update of `kleya-noded`, but not the Node. `kleya node revoke` ends the tasks of a Node that it can reach.

**Pull request 1 is done:** `--detach` without `--space` and `--preset`, and `kleya task list`, `log`, `stop` and `remove`. Its text is in [Tasks](../nodes/specs/07-tasks.md) and the other canonical pages, and is no longer repeated here. What follows is still to come.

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
| [`nodes/specs/07-tasks.md`](../nodes/specs/07-tasks.md) | `wait`, `resume`, `--after`, `--space`, `--preset`, and what `kleya` knows of a harness |
| [`nodes/specs/00-overview.md`](../nodes/specs/00-overview.md) | A non-goal |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | `after`, `continues` and `credentials` of `task-start`, and `until: end` |
| [`02-cli-surface.md`](../02-cli-surface.md) and [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `wait` and `resume` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Tasks at `kleya terminate`; `wait` on a Node that is not ready |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | A row in the section "Secrets for programs" |
| [`07-error-model.md`](../07-error-model.md) | `78` (`TaskLost`) |
| [`08-testing.md`](../08-testing.md) | What the tests of tasks cover |
| [global](../canonical-types.schema.json) and [`nodes`](../nodes/specs/canonical-types.schema.json) schemas | Fold in [Type changes](#type-changes) |

User documentation: [`docs/nodes.md`](../../docs/nodes.md) (the section "Agents that go on without you"), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (exit `78`), [`docs/getting-started.md`](../../docs/getting-started.md) (one example) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (use `--detach` and `wait` for work that takes longer than a few minutes).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/07-tasks.md` (Modify)

The page exists. These parts are added to the sections named, and the assumptions and decisions below that it does not have yet to its closing block:

> ## Commands
>
> ```text
> kleya node exec HANDLE --detach [--after ID] [--memory SIZE] [--preset NAME[=VARIABLE]]... -- PROGRAM [ARG...] < INPUT
> kleya node harness HANDLE --detach [--after ID] [--space SPACE ...] [--memory SIZE] [--preset NAME[=VARIABLE]]... -- PROGRAM [ARG...] < PROMPT
> kleya task wait HANDLE ID
> kleya task resume HANDLE ID [--preset NAME[=VARIABLE]]... < PROMPT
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
> **Start.** `--detach` then takes `--space`, `--preset` and `--after` too.
>
> **Secrets.** stdin carries the input, so nobody can answer a question there. As in the foreground, a secret of `--preset` that needs an answer is then not sent, nothing starts, and the exit is `10`. There are two ways to give an agent its login together with a prompt:
>
> - `kleya creds approve agent` before, which covers [stored secrets on Nodes that this machine has launched](../11-credentials-and-sso.md#approval-in-advance).
> - `kleya space creds sync SPACE --preset agent --node HANDLE` before, at a terminal. It works for every Node and secret. The program gets the login from the Space, and `--preset` is left out.
>
> `kleya task resume` of a task that `kleya node harness` started gives the program the credentials for the attached Library again.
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
> **`log --follow`** also ends when the task is `blocked`, and says so.
>
> **`wait`** waits for the end, writes the output like `log`, and exits as `exec` would have: with the status of the program, or `77` after [memory ran out](../nodes/specs/03-process-io-and-terminals.md). It writes nothing before the end. For a harness that Kleya knows (see below), stdout has only the final report. A task that has ended can be waited for again, with the same result, until it is removed. If the connection ends, `wait` connects again for up to `TASK_WAIT_RECONNECT_SECONDS`, counted from each loss without the time in which the machine slept, and then exits `74`.
>
> **`stop`** of a task that has not started yet deletes it, because it has neither output nor status. After `stop` of one that runs, `wait` gives the status that the program ended with, mostly `143`.
>
> `stop` of a task that has not started, and `remove`, are refused (`2`) while other tasks wait for it. The message names them.
>
> **A Node that is not ready** refuses `resume` (`8`). `wait` works there. Ctrl-C ends `wait` with `130`.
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
> ## What a task survives
>
> | Event | The task | What the operator is told |
> |---|---|---|
> | The operator's machine sleeps or loses its network | Goes on | `wait` connects again |
> | Restart or update of `kleya-noded` while the task is `waiting` or `blocked` | Goes on waiting, and starts when it is its turn | Nothing |
> | Reboot of the Node | Is lost, also if it was waiting, and is not started again. `resume` can continue the session of an agent if the disk was kept | `lost`, `78` |
> | The Node is terminated, also a spot instance that AWS takes back | Is lost with its output and the sessions of the harness | The Node does not answer (`74`). Files that were stored in a Space are there |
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
> **Start.** The supervisor also gets the end of the secrets, which matters only to a task that waits.
>
> **Waiting.** The supervisor of a task with `--after` waits for the lock on the record of the earlier task, which is free once that one has ended or was lost, and then reads its result. It needs neither `kleya-noded` nor polling for that. When it is `blocked`, it goes on listening on its socket. When a `task-start` has `continues`, `kleya-noded` starts that task first and then tells every supervisor that waits for the earlier one about it, also one that has not noticed the end yet. If the start fails, they stay as they are. `TASK_START_SECONDS` counts from the moment at which the program is started.
>
> **Output.** The beginning that is kept has the session ID of a harness, and the end its report. No other host of a Space can read the output.
>
> **Lifetime.** A task for which another waits is kept.
>
> ## Limits
>
> | Constant | Value | Meaning |
> |---|---|---|
> | `TASKS_RUNNING_MAX` | 32 | Tasks on a Node that run, wait or are blocked. A further one is refused (`2`) |
> | `TASK_WAIT_RECONNECT_SECONDS` | 300 | Attempts of `wait` after a loss |
>
> `wait` can wait without end too, which Ctrl-C ends. It reads as much as `log`, and writes reports unchanged.

### `.specs/nodes/specs/00-overview.md` → Non-goals (Add)

> - Dependencies of a task on more than one other task, or on one on another Node.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Stream roles and control framing (`kleya/node/1`) (Modify)

Added to the paragraph on tasks:

> With `after`, `task-start` is answered once the supervisor waits. `continues` names the task whose session goes on, and moves the tasks that it blocks. `until: end` of `task-log` sends nothing before the task has ended. `follow` and `end` also end when the task is `blocked`. `credentials` in `task-start` means the same as in `run`.

### `.specs/02-cli-surface.md` and `.specs/cli/specs/01-command-tree.md` (Modify)

`kleya task` gets two more commands, and SIGINT ends `wait` like `log`:

> ```text
> kleya task wait HANDLE ID
> kleya task resume HANDLE ID [--preset NAME[=VARIABLE]]...
> ```

### `.specs/06-launch-and-connect.md` → Commands on a Node that is not ready (Modify)

`wait` joins the commands of `kleya task` that work there.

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

> - Run chains of [tasks](../nodes/specs/07-tasks.md) with `--after` over real loopback daemons. No test waits for a secret to end: the clock is an argument.

### `.specs/07-error-model.md` → Assumptions and open questions (Add)

> - *Dedicated exit code `78` (`TaskLost`).* **Distinguish work that was cut off from a program that failed and from a Node that does not answer.** After `78` on a Node with control groups it is certain that the program does not run, so a script can start or resume it. After `74` it may still run. On macOS and in a container, `78` can mean both if somebody killed the supervisor, and the message says so.

---

## Type changes

The global schema: `ExitCode` gets `78`, and `Error` gets the variant `TaskLost` with `id` (a `TaskId`) and `reason` (a string).

In [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json), the types of tasks get these parts:

- `TaskNote`: `"session": { "type": "string", "pattern": "^[A-Za-z0-9-]{1,64}$" }`, the session that this task continues.
- `TaskStatus`: the states `waiting` and `blocked`, and `"after": { "$ref": "#/$defs/TaskId" }`, the task that this one waited or waits for. With `waiting` and `blocked` it is required. `started_seconds_ago` counts since the program started or, if it has not, since the task was asked for.
- `task-start`: `after` and `continues`, each a `TaskId`, and `"credentials": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/RunCredentialsId" }] }`, as in `run`.
- `task-log`: `until` can be `end` too.

---

## Implementation notes

### What was tried and read

- **Own unit.** On systemd 252, a service with `Delegate=` and `KillMode=process` whose programs outlived its main process could not be started again (`219/CGROUP`). Leaving tasks in the group of `kleya-noded.service` is therefore not possible on Amazon Linux 2023. The trial is described in [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md#what-was-tried).
- **Claude Code 2.1.358.** `claude -p` reads the prompt from stdin. `stream-json` needs `--verbose`. Each line has `session_id`, `--resume <ID>` keeps the ID, and there can be several `result` messages.
- **Codex**, from its source on 2026-12-26 and not by running it: `codex exec --json` begins with `thread.started`, whose `thread_id` can be used to resume, and `codex exec resume <ID> -` reads the prompt from stdin.

### Pull requests

1. **Start, `list`, `log`, `stop`, `remove`.** Done.
2. **`wait` and `78`.** Replaces the scripts that poll.
3. **`--space` and `--preset`.** The packet of secrets in `task-start`, the note on when access ends. Until then `--detach` with them is refused (`2`).
4. **Harnesses.** The table above in one module of `kleya-cli`, the report in `wait`, and `resume`.
5. **`--after`**, with `waiting`, `blocked`, and `continues` of `resume`. Replaces the script that runs agents one after the other.
6. **`kleya terminate`.**

Pull requests 1 to 4 belong in the same release. An agent in a Space with a stored secret, whose session can be continued, is what the scripts are for, and it needs all four.

- `kleya` appends its additions for a harness to `argv` of the request and not to the note.
- The credentials that a waiting task holds are those that `kleya-noded` had at its start. `kleya library creds revoke` does not reach them, as it does not reach a program that runs.
- A compile-time assertion in `limits.rs` keeps `TASKS_RUNNING_MAX` at no more than `TASKS_KEPT_MAX`, so that the tasks for which others wait never fill all places.

### Tests

- With real loopback daemons: `wait` across a restart gives output and status once; statuses 0, 1, 137 and 143.
- `wait` for a task whose supervisor was killed, or got `SIGTERM`, gives `78`.
- `--after`: an earlier task that ends with 0, 1 and 143, that is lost, that has ended before the start in each of these ways, and that does not exist. Two tasks wait for one, and three in a row. The earlier task ends in the moment in which the later one is asked for. `kleya-noded` is stopped while the earlier task ends, and the later one starts all the same. `resume` of the earlier one moves two blocked tasks, twice in a row. `stop` and `remove` of a task for which another waits are refused. 31, 32 and 33 tasks that run or wait. A waiting task leaves no secret in a file, and after `stop` no process and no record. Three in a row, of which the first fails: `wait` for the last one gives `78`, and after `resume` of the first all go on. The copy of a secret ends one second before, at and after the start of the program.
- `--preset` with an input: without an approval nothing starts (`10`), with one the program has the value. After `resume`, the program of `harness` has the credentials of the Library again.
- On a Node that is not ready, `wait` works, and `resume` gives `8`.
- After a full disk, `wait` has the status.
- `wait` for a Node that never answers, sends no end of a stream, or sends too many bytes. Ctrl-C ends it within a second.
- Recorded output of both harnesses: one and several results, a failure, no report, a line that is cut, a changed format; the program of `resume` for each option in the table. A Node that names another Space in the note gets no secret that the command line does not name.
- A workspace that is paused, one that is fenced and the end of a grant each leave the task running, with writes that fail.
- `terminate` with a running task, with `--yes`, with a yes and then a no in step 3, with a Node that does not answer, and with a no, after which the task still runs.
- [`tools/library-harness-check/`](../../tools/library-harness-check/README.md) gets a step that starts, awaits and resumes a real session of each harness on a throwaway Node. `docs/e2e-aws.md` gets a reboot with a running task.

---

## Merge plan

1. Apply each block to its page with its pull request, and set the date of that page to that of the merge. The text of pull request 1 is there already and is not applied again.
2. Fold the Type changes into the two schemas.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and update `.specs/README.md`.

- **Memory.** The slice, the helper and `MemoryShortage` come from [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md) and are on `main`.
- **Secrets.** `--preset` for one program comes from [Start an agent on a Node in one step](2026-12-26-node_agents.md) and is on `main`. That spec owns the presets, approvals and the author. This one adds only a request that uses them. `required_presets` of that spec is not built yet. If this change is merged first, the sentences on it in `07-tasks.md` and in the row of "Secrets for programs" are left out, and that change adds them with the refusal in `resume`.
- **Many Nodes at once.** The lock for each Node in `kleyad`, `NODES_ASKED_AT_ONCE` and `NODES_ASKED_SECONDS` come from [See the state of all Nodes at once](2026-12-26-node_health.md) and are on `main`.
- [Library](merged/2026-12-26-node_library.md) has its page `06-library.md`. Stream role 9 and the variables for programs are on `main`. Tasks add no role, and get those variables like `run`.
- [More AWS compute backends](2026-12-26-aws_compute_backends.md): Nodes without systemd start the supervisor themselves. The end of a container ends its tasks, like a terminated Node.

---

## Assumptions and open questions

**Assumptions**

- The harnesses keep their sessions in the home directory of the Node. [Claude Code](https://code.claude.com/docs/en/headless) finds a session by its ID from any directory. [Codex](https://learn.chatgpt.com/docs/non-interactive-mode) uses the working directory and sandbox of the session again.
- [See the state of all Nodes at once](2026-12-26-node_health.md) counts tasks with the state `running` and shows access that ends soon. `kleya task list` shows neither disk nor memory nor the end of access.

**Decisions**

- *The copy of a secret ends while a task waits.* **The task is lost.** Kleya keeps no copy of a stored secret in a daemon for longer than a day unless a person says so. A blocked task could otherwise hold one for weeks.
- *`wait` prints at the end.* **Not while the program runs.** It can then connect again without printing something twice. `log --follow` is for watching.
- *One task after another.* **`--after` with one ID on the same Node.** Building and then reviewing with a new agent is what the scripts did most. A task that waits on the Node goes on while the operator's machine sleeps, which a loop around `kleya task wait` does not. Anything with more than one condition, or on several Nodes, stays a script around `wait`.
- *A task that is blocked stays.* **It is neither dropped nor started.** An agent that failed is often continued, for example when the account has reached its limit for some hours. Dropping what comes after it would lose the prompt and mean starting the chain again by hand.
- *No limit on the number of agents.* **`--after` is the limit.** Whoever wants two agents at a time on a Node starts two chains.
- *An agent that has reached the limit of its account is not resumed by itself.* **`wait` gives the status and the report, and the operator resumes.** Each harness says this in its own words and changes them, and guessing wrong would spend the account's next hours on work that nobody asked for.
- *A lost workspace does not stop a task.* **`--no-watch`, as in the foreground.** Hours of work are worth more than an early error, and writes to a paused or fenced workspace fail without harm. An option that stops the program only for a fenced workspace would be one more thing to build and explain.
- *`terminate --yes` ends running tasks.* **It names them and goes on.** `--yes` means that nobody is there to answer. Edits in a Space are still protected by the second question.
- *Two harnesses.* **Claude Code and Codex.** These are the ones that a launched Node will have. Everything else works for the others too.
- *The output is not stored in the Space.* **Not the report either.** Every member of the Space could read it, with any secret in it. An agent that is told to write its report into the workspace does this already, with the usual flush and history.
- *Other harnesses.* **A report and `resume` when somebody needs one.** It takes a row in the table and a recorded session as its test.

- *The session of a harness stays on the Node.* **It is not copied into the Space or to the operator.** It holds everything that the agent has read, which can include secrets, and a harness keeps it in a form of its own that changes. What has to outlive the Node goes into the workspace: commits, and a report that the agent writes as it goes. The documentation says so where it shows `--detach`.

- *No question on `/dev/tty`.* **`--preset` asks only if stdin is a terminal, as today.** A prompt on stdin and a secret without an approval exclude each other, also in the foreground. A question on `/dev/tty` would change [Secrets for programs](../11-credentials-and-sso.md#secrets-for-programs) for every command. The approval covers Nodes that this machine has launched, and `kleya space creds sync` the others.

**Open questions**

- None.

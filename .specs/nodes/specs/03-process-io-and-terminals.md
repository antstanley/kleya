# 03 — Process I/O, Compression and Terminal Lifecycle

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** nodes

`kleya-noded` supervises foreground `exec`, `harness`, and interactive login shell processes over role-tagged `UnixStream` bridges from `kleyad`.

---

## Pipe and PTY rules

- **Backpressure and gathering:** Bound queued bytes to `256 KiB` per channel with independent backpressure so `NodeFrame` control messages (resize, cancel, exit status) remain responsive under output load. Gather program output into writes up to `256 KiB` and flush whenever the child has nothing more ready.
- **Compression (`zstd` level 1):** Pipe-mode `exec` and `harness` compress `INPUT`, `OUTPUT`, and `STDERR` as one standard zstd frame each unless `KLEYA_NO_COMPRESSION=1` is set on the controller. Senders flush blocks whenever their source drains so interactive lines never stall; readers reject frames declaring windows above `8 MiB` or truncated frames. PTY sessions, shells, job steps, and uploaded documents are uncompressed.
- **Pipe vs. PTY lifecycle:** Pipe mode preserves opaque non-UTF-8 bytes, closes only child stdin on `INPUT` FIN, and drains `OUTPUT` and `STDERR` through FIN before sending `Finished(status)`. PTY mode requires a local controller terminal, forwards initial `TerminalSize` (`rows`, `cols`), `TERM`, `Resize` (`TerminalSize`) events, and raw keystrokes (including Ctrl-C), merges stdout/stderr, and restores controller terminal state on every exit path. The controller terminal becomes raw only when all streams of the process are open. From then on SIGTERM and SIGHUP also restore it, and `kleya` exits with `128 + signal`. `kleya-noded` ignores a `Resize` that arrives after the process has ended, until the next `Start`, because the controller may not have read `Finished` yet.
- **Cancellation:** On `Cancel` or session disconnect, `kleya-noded` signals the attached process group (`SIGTERM`), waits up to 5 seconds, then sends `SIGKILL` and reaps remaining group members, cancelling pending job steps. A program that was started with `--detach` belongs to no session and [goes on](07-tasks.md). In pipe mode it goes on reading `stdout` and `stderr` for up to 6 seconds and discards what comes, so that a program that reports its end is not killed by `SIGPIPE` before it has cleaned up. In PTY mode the terminal hangs up, as when a window is closed. On SIGINT `kleya` closes the session, which has the effect of `Cancel`, and exits `130` without waiting for the end of the program. It sends no `Cancel` of its own, because a full control stream could hold that up.
- **Raw output:** `kleya` writes `OUTPUT` and `STDERR` bytes to the operator's stdout and stderr unchanged in both modes, including control sequences. Escaping them would corrupt binary output and break terminal programs. Control frames are not part of these streams, and their text is escaped. The two streams are independent, as is their backpressure: each keeps its own order, but nothing keeps the order between them. If both go to one terminal or file, parts of one may appear between parts of the other. PTY mode has one stream and keeps the order.
- **End of the output:** After `Finished`, `kleya` passes on everything the Node still sends, however slowly the operator's program reads it. If the end of a stream does not arrive, and nothing else does for `STREAM_DRAIN_TIMEOUT` (10 seconds), or if a byte cannot be written, the output is incomplete: the command returns `Io` (74) instead of `0`. A status of the process other than `0` is kept. `kleya` does not wait for more input once the process has ended.
- **End without a result:** If the control stream ends before `Finished`, `kleya connect`, `node exec`, `node harness` and `node apply` return `Io` (74) and `the connection to Node 'dev' ended before the program did. kleyad or kleya-noded may have restarted there, and the program was then ended`. `node configure`, `node copy` and `node terminal`, which wait for an answer and not for a program, return `the connection to Node 'dev' ended before it answered. kleyad or kleya-noded may have restarted there` (74). The Node can have carried out the request all the same. If the session ends while it is being opened, before the Node has said whether it is ready, every command returns that second message. If the two revisions differ, it names them instead, because that is why a Node hangs up.
- **A Node that is gone:** After the end without a result, and at no other time, `kleya` asks the provider of the Node once with `describe`, for at most `LOST_NODE_ASKED_SECONDS` (10). If the Node is stopping, stopped, terminating or terminated, that takes the place of the guess about the daemons: `the connection to Node 'dev' ended before the program did: aws says that the Node is being terminated, because the provider has taken its spot capacity back`. The part after the comma needs `reclaimed`. If the provider says that the Node runs, does not know it, cannot be asked or does not answer in time, the message is the one above. The exit code is 74 in each case. A Node that was enrolled by hand has no provider to ask.
- **Refusal while `kleya` waits for something else:** From `Start` on, `kleya` reads the control stream also while it opens a stream, waits for one of the Node, or sends or receives a document or file. `Invalid`, `Failed` and the end of the control stream end the command at once. Any other frame that is read early counts once that wait is over, because `kleyad` announces streams over another connection. If the program has ended and its streams do not open, its output is lost: a status other than `0` is kept, and `0` becomes `Io` (74). If a stream breaks first, `kleya` waits up to `NODE_REASON_SECONDS_MAX` (5) for the reason of the Node, and reports that in place of the broken stream. An error of this host, such as a file that cannot be read or written, is reported without that wait. If a stream with output of a program is open already, `kleya` first passes on what has arrived of its output, until nothing has come for `LOST_OUTPUT_PAUSE_MILLIS` (500). After a refusal `kleya` drops its connection to `kleyad`, which then closes the session.

## Environment of programs

A program starts with these variables and no others from the daemon. Later rows replace earlier ones:

| Source | Variables |
|---|---|
| `kleya-noded` | `HOME`, `USER`, `LANG`, `PATH`, `TERM` with a PTY, and `KLEYA_RUNTIME_DIR` with the runtime directory of the daemon, so that `kleya` on the Node reaches the same daemons |
| `RemoteMachine.env`, then `RemoteJob.env` | As configured |
| [Library](06-library.md) | `KLEYA_MCP_<SERVER>__<NAME>` for each credential that `kleya-noded` has now for the attached Library, in programs of `kleya node harness`, `kleya node terminal` and `kleya connect`, and in the shell of `kleya launch --connect`. Programs of `kleya node exec` and jobs get none |
| Secrets of the command | Those of [`--preset`](../../11-credentials-and-sso.md#secrets-for-programs), for a program, a shell, a terminal adapter or every step of a job. If they have a variable of the `agent` preset, the other variables of that preset are removed, so that a program never has two logins |

`PATH` has `~/.local/bin`, `~/.cargo/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin` and `~/.local/share/mise/shims`, in this order and with the home directory written out. It is the same on Linux and macOS, whether or not mise is installed. The last one has the [commands that mise installs](../../05-bootstrap-rendering.md#nodejs). Because it is last, a shim never replaces a program of the same name in another directory. A `PATH` in the `env` of `RemoteMachine` or `RemoteJob` replaces the whole value, so it must name the shims itself if they are wanted. The settings of mise that Kleya writes are only on Nodes that it has launched in AWS. Elsewhere mise has its own defaults, and a shim fails in a repository with configuration that is not trusted, until the user runs `mise settings shims.untrusted_config=skip`. A Library server whose command is in none of these directories is reported in `missing_commands`. A shim counts as present even if the version that it would start is not installed yet.

If a program is not found, the reason names it and the `PATH`: `program 'codex' not found in /home/ec2-user/.local/bin:…`. A program that was named with a `/` is not sought there, and the reason has no `PATH`. Pipes, a PTY, the steps of a job and a remote `TerminalAdapter` give the same reason. A reason has at most 200 characters: of a program name with more than 100 the end is kept, and a reason that was cut ends in `…`.

---

## Control groups and memory

On Linux with cgroup v2, `kleya-noded` puts each session into a control group of its own. A session here is what one `Run`, `Shell`, `Terminal` or `Apply` request starts, with everything that these programs start themselves.

```text
kleya.slice                      MemoryMax=85%
└── kleya-noded.service          Delegate=memory, OOMPolicy=continue
    ├── daemon                   kleya-noded itself
    ├── session-<op-ID>          one session, memory.max=80% of the above, or its own limit
    └── session-<op-ID>
```

**How it gets there.** `Delegate=memory` lets the unprivileged `kleya-noded` make groups below its own and set their limits. It needs no `sudo` and no call to systemd. At its start it moves itself into `daemon`, because a group with processes of its own cannot divide memory among its children. It does so only if the group was delegated to it: the group has the mark of systemd (`user.delegate`), or belongs to the user of `kleya-noded` below one that does not. Write access alone is not enough, because systemd takes back what it has not delegated. A program is started through `kleya-noded` itself, which enters the group of the session and then replaces itself by the program. No process of the session is therefore ever outside the group.

**When memory runs out.** The kernel ends one process, the one that uses the most. It does not end the whole session, so an agent whose build lost its linker goes on and can read the error. An agent that itself uses more than each compiler of its build can be the one that is ended. A build in a session of its own rules that out.

| What is used up | Where the kernel looks for a process |
|---|---|
| The limit of a session | In that session only |
| The 85 % for all programs of the Node | In all sessions. It takes at least two that use much, because one alone reaches its own limit first. The process that is ended is usually of the session that grew, but can be of another with a larger process. Only limits that together stay below the 85 % rule that out |
| The memory of the whole machine | Everywhere, but programs of sessions first |

The last row holds because each program starts with an `oom_score_adj` of at least `SESSION_OOM_SCORE_ADJ` (500), and the daemons of Kleya with 0. On Linux it also applies where there are no control groups. The 15 % outside of the slice are for the kernel, `kleyad`, `kleya-spaced` and the system. Edits in a Space depend on the two daemons, and a program that writes to the mount can only go on if `kleya-spaced` has memory.

**Limits.** Without a setting, a session may use `SESSION_MEMORY_PERCENT` (80) percent of the tightest `memory.max` above it, or of the memory of the machine if that is less. On a launched Node that is 68 % of the memory, and at least 17 % stay for the other sessions. `kleya-noded` computes it when the session starts. `--memory` replaces it for a session, and `memory` in `RemoteMachine` for each session without `--memory`. The size is a whole number with `MiB` or `GiB`, from `SESSION_MEMORY_BYTES_MIN` (64 MiB) to `SESSION_MEMORY_BYTES_MAX` (16 TiB). A limit above the 85 % is accepted, and then only the 85 % count. The page cache counts as memory, but the kernel gives it up before it ends a process.

**Files in memory.** Files in `/tmp` count as memory where that is a `tmpfs`, as on Amazon Linux 2023. Ending a process does not free them, so a session that fills `/tmp` can lose one process after the other. The limit of the session keeps that inside it. The files stay after the session, and then count for all programs together until somebody deletes them.

**Without control groups.** macOS, most containers, and Linux hosts whose unit does not have these settings start programs without a limit, and `kleya-noded` logs the reason once. A request with a limit is refused there with `Invalid`, for example `this Node cannot limit memory: kleya-noded has no control group of its own`, and so is a machine document with `memory`. A limit is never ignored silently. `kleya-noded` opens the streams of a program before it refuses one, because a `kleya` of an earlier revision waits for them before it reads the answer. If the group of one session cannot be made although others could, a session without `--memory` and `memory` starts without one and `kleya-noded` logs why: a Node on which nothing starts could not be repaired. A request whose operation ID belongs to a session that has not ended is refused.

**What the caller is told.** When the program has ended, `kleya-noded` reads how many processes of the session the kernel has ended, and sends that in `Finished` as `memory`. `kleya` prints one line on stderr:

```text
memory ran out: the kernel ended 1 process of this session, which reached its limit of 8 GiB. The program ended with status 101
memory ran out: the kernel ended 1 process of this session, because all programs on the Node together reached 26.1 GiB. The program ended with status 137
memory ran out: the kernel ended 1 process of this session, because the machine had no memory left. The program ended with status 137
```

The line names a loss in this session only. A session that lost nothing gets none, whoever used up the memory. If the command fails with `77`, the line is its error message. If the output of the program ended within a line, `kleya` ends that first. Processes in groups that the programs made below that of the session count as well. If one of those reached a limit that a program had set there, the line says `which reached its limit` without a size.

For `kleya node exec`, `kleya node harness` and `kleya node apply`, also as part of `kleya launch`, a status other than `0` becomes `77`. With `0` the program has coped with the loss, and the command exits `0`. A status of `75` stays, because [a lost workspace](../../07-error-model.md#exit-code-mapping) needs another answer. For `Apply` this holds for the job as a whole. `kleya connect` and the shell of `kleya launch --connect` print the line and keep the status of the shell, which is that of the last command in it.

A request that fails without a status, for example because the next step of a job names a program that was never built, returns `Failed` as usual (74), and its reason ends with `(the kernel had ended 1 process of this session for lack of memory)`. If the program ended with `0` but some of its output was lost, the command prints the line and returns `Io` (74). If SIGINT ends `kleya` after `Finished` has arrived, for example while the rest of the output is on its way, it prints the line and exits `130`. A long reason is cut so that the note about the loss stays. A controller of another revision, which only `KLEYA_ALLOW_REVISION_MISMATCH=1` admits, gets `Finished` without `memory`: an older one would refuse the frame and lose the status too.

**End of a session.** Signals go to the process group, as described above. A program that has left it, such as the server of `tmux` or a build daemon, goes on in the control group and stays under the limit of the session that started it. `kleya-noded` tries to remove the group of a session when that ends, and those that were not empty then whenever another session begins or ends. Groups that the programs made below it go with it, once no program is left in any of them. A stop or restart of `kleya-noded.service` ends everything that is left.

---

## Assumptions and open questions

**Assumptions**

- Process-group termination manages cooperative tools and harnesses; deliberate daemonization remains outside this lifecycle guarantee.
- The kernel chooses by memory use and `oom_score_adj`. Kleya has no say beyond the latter.
- A program can lower its `oom_score_adj` to that of `kleya-noded`, change the limit of its own session and move itself to the group of another one. It then still counts for the 85 %, unless it uses `sudo`, which a launched Node allows for everything. All programs of a Node run as the same user, who is one trust boundary, so the groups protect against accidents and not against malice.

**Decisions**

- *Raw terminal only while the process runs.* **Leave Ctrl-C an interrupt until then.** Otherwise it is a byte that nobody reads while `kleya` waits up to 30 seconds for a Node that is gone.
- *Keep compression inside `kleya-noded` and `kleya` CLI, not `kleyad`.* **Let `kleyad` bridge raw bytes while capabilities choose framing and zstd compression.** Keeps `kleyad` minimal and avoids double-compressing already-compressed `.spack` or `zstd` streams.
- *Way to a control group.* **Delegation to `kleya-noded`.** A transient scope of the system manager needs root for each session, and Amazon Linux 2023 has no `polkit` that could give that right alone. The manager of the user needs lingering and a second bus, and starts programs outside of the unit that the operator looks at.
- *One process, not the session.* **`memory.oom.group` stays 0.** The largest process is mostly a compiler or linker, and the agent that started it can use fewer jobs. Ending the session would lose the work of hours for the fault of one command.
- *Usual limit of a session.* **80 % of what all programs may use.** Without one, a single build that grows can cost another session its largest process, and a full `/tmp` can end all of them. Two large builds at once can still reach the 85 % together. A limit that rules this out for any number of sessions would be too small for one build. An operator who runs several agents knows how many, and sets `memory` once. `--memory` with the size of the machine gives one build all of the 85 %.
- *The common limit is a unit of systemd.* **`kleya.slice`, not a group that `kleya-noded` limits.** It also covers `kleya-noded` itself, can hold further units, and `systemctl set-property kleya.slice MemoryMax=…` changes it while programs run.
- *`oom_score_adj` of programs, not of the daemons.* **Raise the former.** Raising needs no right, so it also works in containers, on hosts set up by hand and after a mere update.
- *Sessions end with `kleya-noded`.* **No `KillMode=process`.** systemd 252 cannot start a process in a group that already divides its memory, so a restart with programs left would fail with `219/CGROUP`.
- *`77` for every failure after a kill.* **Also if the program ended much later, but not for a shell or for `75`.** A shell for people often outlives many failures, and its status says nothing about them. Kleya cannot know what a build tool made of the loss. The line on stderr has the status of the program, so nothing is hidden. An agent that lost a compiler, recovered and then failed for another reason is reported with `77` too.
- *Processes that leave their process group.* **They live on, as before.** Terminal servers and build daemons are started this way on purpose.
- *Place of mise's shims.* **Last in `PATH`.** A tool that a repository or `npm install -g` brings can have commands named `claude`, `codex`, `git` or `kleya`, and mise makes shims for them. Last, they cannot replace the installed ones. The price: where `/usr/local/bin` or `/usr/bin` has a `node` or `python3`, that one runs, and not the version of mise. A user who wants mise first sets `PATH` in the machine settings.
- *Shims on every Node.* **No check for mise.** A directory that does not exist costs nothing, and mise that is installed later works at once. If mise keeps its shims elsewhere (`MISE_DATA_DIR`, `XDG_DATA_HOME`, or its setting `shims_dir`), the user sets `PATH`.

**Open questions**

- (None at this stage.)

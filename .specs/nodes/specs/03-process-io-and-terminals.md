# 03 — Process I/O, Compression and Terminal Lifecycle

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** nodes

`kleya-noded` supervises foreground `exec`, `harness`, and interactive login shell processes over role-tagged `UnixStream` bridges from `kleyad`.

---

## Pipe and PTY rules

- **Backpressure and gathering:** Bound queued bytes to `256 KiB` per channel with independent backpressure so `NodeFrame` control messages (resize, cancel, exit status) remain responsive under output load. Gather program output into writes up to `256 KiB` and flush whenever the child has nothing more ready.
- **Compression (`zstd` level 1):** Pipe-mode `exec` and `harness` compress `INPUT`, `OUTPUT`, and `STDERR` as one standard zstd frame each unless `KLEYA_NO_COMPRESSION=1` is set on the controller. Senders flush blocks whenever their source drains so interactive lines never stall; readers reject frames declaring windows above `8 MiB` or truncated frames. PTY sessions, shells, job steps, and uploaded documents are uncompressed.
- **Pipe vs. PTY lifecycle:** Pipe mode preserves opaque non-UTF-8 bytes, closes only child stdin on `INPUT` FIN, and drains `OUTPUT` and `STDERR` through FIN before sending `Finished(status)`. PTY mode requires a local controller terminal, forwards initial `TerminalSize` (`rows`, `cols`), `TERM`, `Resize` (`TerminalSize`) events, and raw keystrokes (including Ctrl-C), merges stdout/stderr, and restores controller terminal state on every exit path. The controller terminal becomes raw only when all streams of the process are open. From then on SIGTERM and SIGHUP also restore it, and `kleya` exits with `128 + signal`. `kleya-noded` ignores a `Resize` that arrives after the process has ended, until the next `Start`, because the controller may not have read `Finished` yet.
- **Cancellation:** On `Cancel` or session disconnect, `kleya-noded` signals the attached process group (`SIGTERM`), waits up to 5 seconds, then sends `SIGKILL` and reaps remaining group members, cancelling pending job steps. In pipe mode it goes on reading `stdout` and `stderr` for up to 6 seconds and discards what comes, so that a program that reports its end is not killed by `SIGPIPE` before it has cleaned up. In PTY mode the terminal hangs up, as when a window is closed. On SIGINT `kleya` closes the session, which has the effect of `Cancel`, and exits `130` without waiting for the end of the program. It sends no `Cancel` of its own, because a full control stream could hold that up.
- **Raw output:** `kleya` writes `OUTPUT` and `STDERR` bytes to the operator's stdout and stderr unchanged in both modes, including control sequences. Escaping them would corrupt binary output and break terminal programs. Control frames are not part of these streams, and their text is escaped. The two streams are independent, as is their backpressure: each keeps its own order, but nothing keeps the order between them. If both go to one terminal or file, parts of one may appear between parts of the other. PTY mode has one stream and keeps the order.
- **End of the output:** After `Finished`, `kleya` passes on everything the Node still sends, however slowly the operator's program reads it. If the end of a stream does not arrive, and nothing else does for `STREAM_DRAIN_TIMEOUT` (10 seconds), or if a byte cannot be written, the output is incomplete: the command returns `Io` (74) instead of `0`. A status of the process other than `0` is kept. `kleya` does not wait for more input once the process has ended.

## Environment of programs

A program starts with these variables and no others from the daemon. Later rows replace earlier ones:

| Source | Variables |
|---|---|
| `kleya-noded` | `HOME`, `USER`, `LANG`, `PATH`, `TERM` with a PTY, and `KLEYA_RUNTIME_DIR` with the runtime directory of the daemon, so that `kleya` on the Node reaches the same daemons |
| `RemoteMachine.env`, then `RemoteJob.env` | As configured |

If a program is not found, the reason names it and the `PATH`: `program 'codex' not found in /home/ec2-user/.local/bin:…`. A program that was named with a `/` is not sought there, and the reason has no `PATH`. Pipes, a PTY, the steps of a job and a remote `TerminalAdapter` give the same reason. A reason has at most 200 characters: of a program name with more than 100 the end is kept, and a reason that was cut ends in `…`.

---

## Assumptions and open questions

**Assumptions**

- Process-group termination manages cooperative tools and harnesses; deliberate daemonization remains outside this lifecycle guarantee.

**Decisions**

- *Raw terminal only while the process runs.* **Leave Ctrl-C an interrupt until then.** Otherwise it is a byte that nobody reads while `kleya` waits up to 30 seconds for a Node that is gone.
- *Keep compression inside `kleya-noded` and `kleya` CLI, not `kleyad`.* **Let `kleyad` bridge raw bytes while capabilities choose framing and zstd compression.** Keeps `kleyad` minimal and avoids double-compressing already-compressed `.spack` or `zstd` streams.

**Open questions**

- (None at this stage.)

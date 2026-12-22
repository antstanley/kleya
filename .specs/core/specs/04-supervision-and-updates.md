# 04 — Capability Supervision and Atomic Updates

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

`kleyad` owns binary verification, atomic replacement, probation rollback for itself, and lifecycle supervision for pluggable capability binaries installed alongside it in `/opt/kleya/bin/` (Linux Nodes) or `~/.local/bin/` / beside `kleya` (workstations).

---

## Independent unit topology

On Linux Nodes, each component runs as its own unprivileged systemd unit owned by the development user (`ec2-user` on AL2023 or the configured service user on bare-metal Linux):

| Unit | Binary | Restart / failure behavior |
|---|---|---|
| `kleyad.service` | `/opt/kleya/bin/kleyad` | Always enabled; `MemoryMax=50%`; `RuntimeDirectoryPreserve=restart`; `ExecStartPre=/usr/local/libexec/kleyad-restore`, `ExecStopPost=/usr/local/libexec/kleyad-unconfirmed` |
| `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock` |
| `kleya-spaced@<space>.service` | `/opt/kleya/bin/kleya-spaced` | Per-Space template unit enabled per mounted Space; survives `kleyad` and `kleya-noded` restarts and upgrades without dropping its `127.0.0.1` NFSv3 mount |

---

## Atomic updates and capability push (`kleya/core/1`)

- **Receiving a pushed binary.** `CoreFrame::InstallCore` and `CoreFrame::InstallCapability` share one receiver. It takes the next unidirectional stream of the session within `BINARY_PUSH_ACCEPT_SECONDS_MAX` (30), then reads exactly `size` bytes (1 to `CAPABILITY_BINARY_BYTES_MAX`, 268,435,456) and the end of the stream within `BINARY_PUSH_BODY_SECONDS_MAX` (900). It writes 64 KiB at a time to an owner-only file beside the destination and hashes as it writes. The controller reads its file in the same steps, so apart from the connection's flow-control windows neither end needs memory for a whole binary. The directory must pass the trusted `bin_dir` check. The `BLAKE3` digest is compared before the file is run or renamed. An operation that is not done when its limit is reached has failed. A body that is short, long, late or has another digest is deleted, changes nothing and is answered with `CoreFrame::Error`.
- **Updating `kleyad` (`CoreFrame::InstallCore { size, blake3, revision }`).** A Node accepts a new `kleyad` only as this frame, inside a session whose handshake has completed. Nothing sent before the handshake selects another exchange: after the revision announcements the only opening a Node accepts is `CoreFrame::Challenge`, and any other bytes end the connection. `kleyad` receives the binary beside its own executable, runs the staged file with the single argument `revision`, an empty environment and a limit of `CORE_UPDATE_REVISION_CHECK_SECONDS_MAX` (20), and requires the announced revision as output. This also refuses a binary built for another architecture. It then hard-links the running executable to `kleyad.previous`, writes `kleyad.pending`, renames the staged file into place and flushes the directory. From that point the restart is committed: it follows even if the connection fails or the session ends first, and `kleyad` starts no further core session. `kleyad` answers `CoreFrame::Ok`, waits up to three seconds from the rename for the controller to close the connection so the reply is not lost, closes its endpoint, releases its state lock and `exec`s the new binary with its original arguments. A refusal answers `CoreFrame::Error` with code `io` and leaves the executable and its directory as they were.
- **Probation and rollback of `kleyad`.** A `kleyad` that finds `kleyad.pending` when it starts is on probation for `CORE_UPDATE_PROBATION_SECONDS` (120) plus `CORE_UPDATE_STARTUP_GRACE_SECONDS` (30). Completing a paired handshake with its controller removes the mark. Only a process that started with the mark may remove it: a mark that appears later belongs to the next binary, so the process that installed an update cannot confirm it. If the time passes first, or if the `exec` fails, `kleyad` moves `kleyad.previous` back, removes the mark and exits with status 1 for its supervisor to restart it. `kleyad-restore` and `kleyad-unconfirmed` cover a new binary that stops earlier.
- **Pushing and updating capabilities (`CoreFrame::InstallCapability` / `EnableCapability` / `DisableCapability`).** Over an authenticated `kleya/core/1` session, `kleya` CLI may push a `blake3.sum`-verified capability binary (for example `kleya-noded` or `kleya-spaced`, streaming the binary bytes on a dedicated unidirectional stream following `CoreFrame::InstallCapability` so `FRAME_MAX = 65_536` is never exceeded) or instruct `kleyad` to enable, disable, or stage an update for `/opt/kleya/bin/kleya-<cap>d`:
  - For stateless/reconnectable capabilities (`kleya-noded`), `kleyad` atomically swaps the binary and restarts `kleya-noded.service` (keeping `kleya-noded.previous` and rolling back if it fails to register on `kleyad.sock` within 15 seconds). Once the binary has arrived, the installation and its rollback run to the end also when the session ends first, even if a revocation ended it. Only the end of `kleyad` itself cuts them short.
  - For stateful mount-holding capabilities (`kleya-spaced`), `kleyad` atomically swaps `/opt/kleya/bin/kleya-spaced` on disk without killing active `kleya-spaced@<space>.service` units; active mounts stay on the running inode until unmounted or explicitly restarted, while new mounts start on the updated binary.
  - One replacement runs at a time on a Node. While one can still roll back, another pushed capability or `kleyad` is refused with code `io` and changes nothing, because a second swap would take an unproven binary for the previous good one and a restart of `kleyad` would lose the rollback. After a new `kleyad` is in place, the old process installs nothing more.
- **Release verification:** All release archive downloads (`kleya-cli-<target>.tar.xz`, `kleya-daemon-<target>.tar.xz`, `node-daemon-<target>.tar.xz`, `space-daemon-<target>.tar.xz`, `kleya-node-aws-<target>.tar.xz`, `kleya-enroll-aws-<target>.tar.xz`) verify length and `BLAKE3` digest against `blake3.sum` over HTTPS enforcing TLS 1.3 minimum with `X25519MLKEM768` preferred first on `aws-lc-rs`.

---

## Assumptions and open questions

**Assumptions**

- Unlinking or atomically renaming an executable on Linux and macOS leaves already-running processes executing cleanly from their mapped inode until they exit.
- A supervisor restarts `kleyad` after a failure exit. `kleyad.service` does. A `kleyad` started by hand is rolled back on disk when its probation expires but stays stopped until someone starts it. Only `kleyad-restore` restores the previous binary when a new one exits by itself, so without it an operator does.
- The controller is trusted to choose the binary. A paired controller can already install `kleya-noded`, which runs commands as the same user, so `InstallCore` gives it no new authority.

**Decisions**

- *Stage-without-kill upgrades for mount-holding capabilities.* **Swap `kleya-spaced` on disk without restarting active Space units.** Prevents `kleya update` or `kleya node update` from returning `EIO` to agents holding open file descriptors on active NFSv3 mounts.
- *15-second registration probation for restarted capabilities.* **Roll back `kleya-<cap>d` to `.previous` if it fails to register on `kleyad.sock`.** Mirrors `kleyad`'s own rollback guarantee without requiring manual SSH recovery.
- *`kleyad` updates as an authenticated frame.* **Accept a new `kleyad` only inside a completed `kleya/core/1` session.** Replacing the daemon gets the same proof as every other privileged operation. Builds whose announcement, `Hello`, handshake or `InstallCore` encoding differ cannot update each other, and such a Node is relaunched or updated on the host.
- *A separate frame from `InstallCapability`.* **Share the receiver, not the frame.** `kleyad` has no capability name, no `restart_mode` and no registration to wait for, and its success is known only after it reconnects.
- *No publisher signature.* **The Node checks the digest and revision its controller announced.** Releases carry no signature, and locally built binaries must remain installable.
- *The restart does not depend on the session.* **Commit the restart when the new binary is in place.** The controller closes the connection as soon as it has the reply, and a restart that waited inside the session would be lost with it.
- *One replacement at a time.* **Refuse a second pushed binary instead of queueing it.** The wait is at most 75 seconds, repeating the command is safe, and a queue would hold the controller past its own limit.

**Open questions**

- Which parts of the handshake and of `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated?

# 04 — Capability Supervision and Atomic Updates

**Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** core

`kleyad` owns binary verification, atomic replacement, probation rollback for itself, and lifecycle supervision for pluggable capability binaries installed alongside it in `/opt/kleya/bin/` (Linux Nodes) or `~/.local/bin/` / beside `kleya` (workstations).

---

## Independent unit topology

On Linux Nodes, each component runs as its own unprivileged systemd unit owned by the development user (`ec2-user` on AL2023 or the configured service user on bare-metal Linux):

| Unit | Binary | Restart / failure behavior |
|---|---|---|
| `kleyad.service` | `/opt/kleya/bin/kleyad` | Always enabled; `MemoryMax=50%`; `RuntimeDirectoryPreserve=restart`; `ExecStartPre=/usr/local/libexec/kleyad-restore`, `ExecStopPost=/usr/local/libexec/kleyad-unconfirmed` |
| `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock`; `Slice=kleya.slice`, `Delegate=memory`, `OOMPolicy=continue`, so that a lack of memory in [one session](../../nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) does not stop it |
| `kleya.slice` | None | `MemoryMax=85%` for `kleya-noded` and all programs that it starts. `kleyad` and `kleya-spaced` are outside |
| `kleya-spaced@<space>.service` | `/opt/kleya/bin/kleya-spaced` | Per-Space template unit, never enabled; `kleyad` starts it when a controller attaches the Space, and when `kleyad` starts while the Space has a [local store](../../spaces/specs/05-loopback-nfs-and-recovery.md#retained-local-store); `Restart=on-failure`; survives `kleyad` and `kleya-noded` restarts and upgrades without dropping its `127.0.0.1` NFSv3 mount |

### Rights to control units

`kleyad` restarts a unit with `sudo -n -- /usr/bin/systemctl restart -- <unit>`, or without `sudo` if it runs as root. On workstations it uses `systemctl --user`. A launched Node has a [sudo rule](../../05-bootstrap-rendering.md#restart-rule) for exactly this command. On another Linux host whose `kleyad` is a system service, the operator [adds it](../../../docs/nodes.md#letting-kleyad-restart-services). `kleyad.service` must not set `NoNewPrivileges`, which would disable `sudo`. `kleyad` asks for no other right and uses `sudo` for nothing else:

- **Asking for the state of a unit** (`systemctl show`) needs none and is limited to `UNIT_STATE_SECONDS_MAX` (5).
- **`EnableCapability`** changes nothing if the unit is enabled and runs, and restarts it if it is enabled and stopped. So enabling `nodes` on a launched Node succeeds, and with it `kleya cap update nodes --node`, which enables after every push. A unit that is not enabled needs `systemctl enable`, which `kleyad` runs with its own rights only. For `spaces` with the instance `default` it asks systemd nothing: a Space's daemon starts from the binary on disk when the Space is mounted, so the capability is enabled once a trusted `kleya-spaced` is in `bin_dir`. Without one the answer is `io`. With the name of a Space as the instance, it starts the daemon of that Space and answers once it has registered on `kleyad.sock`, within `SPACE_START_SECONDS_MAX` (50). It changes nothing for a Space that is registered. If the unit runs already, it waits, and looks at the unit every second: one whose daemon was ending after an unmount is started again once it has stopped. A unit that goes on running is never restarted, because it may have a mount. The controller sends it before it asks a Space for its `EnrollInfo`. A Space that is itself named `default` cannot be told from the capability, so `kleya space attach --node` and `kleya launch --space` refuse it with exit code `2`.
- **Spaces with a local store.** When `kleyad serve --system-node` starts, it looks in `/var/lib/kleya/spaces/<space>/` for a local store, or for the record of the chosen [place](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) of one, and starts the unit of each such Space that does not run. A place that is missing counts as a store, because it may have one. After a restart of the Node, each Space that may have edits can therefore say so. A failure is logged and holds up nothing else.
- **`DisableCapability`** runs `systemctl stop` and `systemctl disable` with its own rights only.

On a launched Node systemd refuses both changes. The answer is then `io`, names the command to run on the host (`sudo systemctl enable --now <unit>` or `sudo systemctl disable --now <unit>`), and nothing has changed. Only the paired controller can send these frames, through `kleya cap enable`, `kleya cap update` and `kleya cap disable` with `--node`. They name the instance `default`. `kleya space attach --node` and `kleya launch --space` send `EnableCapability` with the name of the Space. `DisableCapability` finds no such unit for `spaces`, because each Space has its own, and the answer says so.

A restart, and the two steps of enabling or disabling a unit together, are limited to `UNIT_COMMAND_SECONDS_MAX` (30), so the controller still waits for the answer. systemd may finish a job after that limit. `kleyad` reads at most `UNIT_OUTPUT_BYTES_MAX` (4,096) of each of its output streams and passes on the first line that explains a failure.

---

### Programs that a daemon starts by name

`kleyad`, `kleya-noded` and `kleya-spaced` run for a long time with the `PATH` of whoever has started them. `npm run` and `direnv` put directories of a project there, and everybody who can push to the project decides what is in them.

**`PATH`.** When `serve` begins, a daemon leaves in its `PATH` only absolute directories that are there and that count. It looks at the first `SEARCH_PATH_DIRS_MAX` (256), all at once, and leaves out one that has not answered after `SEARCH_PATH_LOOK_MILLIS` (1,000), such as one on a mount whose server is gone. If none is left, it takes `/usr/bin:/bin:/usr/sbin:/sbin`. This also decides what a library starts, such as the `sh` with which the AWS SDK runs a `credential_process`.

**What counts.** A directory, or a program in it, counts if both of these hold:

- **Nobody but the user and root can replace it**, by the rules for [`bin_dir`](03-capability-bus-ipc.md). A program may be a link. It is followed at most `PROGRAM_LINKS_MAX` (8) times, and the same holds for the directory of each link and for the file. Two groups may write: on macOS `admin`, because Homebrew lets it write to its directories and its members can become root, and elsewhere the group of the user alone, which has the name of the user and no other member.
- **It is in no project.** A directory is in one if it is below a `node_modules`, or if it or one above it has `.git`, `.jj`, `.hg`, `.envrc`, `package.json` or `repo/.git`, the last of which is the root of a Space. These are never taken for a project: the home directory, a hidden directory directly in it, such as `~/.asdf`, and `/`, `/usr`, `/usr/local`, `/opt/homebrew` and `/home/linuxbrew/.linuxbrew`. Only the path itself is judged, and not where a link leads: a `~/.local/bin` that is a link into a repository of dotfiles is the choice of the user.

`kleya-spaced` looks up `git` and `jj` by these rules each time that it needs one, and [passes over the Space itself](../../spaces/specs/02-namespace-and-vcs.md) as well. If none counts, the error names the first one that was passed over and why, as in `/home/me/site/node_modules/.bin/git is not used, because it is in the project /home/me/site`.

---

## Atomic updates and capability push (`kleya/core/1`)

- **Receiving a pushed binary.** `CoreFrame::InstallCore` and `CoreFrame::InstallCapability` share one receiver. It takes the next unidirectional stream of the session within `BINARY_PUSH_ACCEPT_SECONDS_MAX` (30), then reads exactly `size` bytes (1 to `CAPABILITY_BINARY_BYTES_MAX`, 268,435,456) and the end of the stream within `BINARY_PUSH_BODY_SECONDS_MAX` (900). It writes 64 KiB at a time to an owner-only file beside the destination and hashes as it writes. The controller reads its file in the same steps, so apart from the connection's flow-control windows neither end needs memory for a whole binary. The directory must pass the trusted `bin_dir` check. The `BLAKE3` digest is compared before the file is run or renamed. An operation that is not done when its limit is reached has failed. A body that is short, long, late or has another digest is deleted, changes nothing and is answered with `CoreFrame::Error`.
- **Updating `kleyad` (`CoreFrame::InstallCore { size, blake3, revision }`).** A Node accepts a new `kleyad` only as this frame, inside a session whose handshake has completed. Nothing sent before the handshake selects another exchange: after the revision announcements the only opening a Node accepts is `CoreFrame::Challenge`, and any other bytes end the connection. `kleyad` receives the binary beside its own executable, runs the staged file with the single argument `revision`, an empty environment and a limit of `CORE_UPDATE_REVISION_CHECK_SECONDS_MAX` (20), and requires the announced revision as output. This also refuses a binary built for another architecture. It then hard-links the running executable to `kleyad.previous`, writes `kleyad.pending`, renames the staged file into place and flushes the directory. From that point the restart is committed: it follows even if the connection fails or the session ends first, and `kleyad` starts no further core session. `kleyad` answers `CoreFrame::Ok`, waits up to three seconds from the rename for the controller to close the connection so the reply is not lost, closes its endpoint, releases its state lock and `exec`s the new binary with its original arguments. A refusal answers `CoreFrame::Error` with code `io` and leaves the executable and its directory as they were.
- **Probation and rollback of `kleyad`.** A `kleyad` that finds `kleyad.pending` when it starts is on probation for `CORE_UPDATE_PROBATION_SECONDS` (120) plus `CORE_UPDATE_STARTUP_GRACE_SECONDS` (30). Completing a paired handshake with its controller removes the mark. Only a process that started with the mark may remove it: a mark that appears later belongs to the next binary, so the process that installed an update cannot confirm it. If the time passes first, or if the `exec` fails, `kleyad` moves `kleyad.previous` back, removes the mark and exits with status 1 for its supervisor to restart it. `kleyad-restore` and `kleyad-unconfirmed` cover a new binary that stops earlier.
- **Pushing and updating capabilities (`CoreFrame::InstallCapability` / `EnableCapability` / `DisableCapability`).** Over an authenticated `kleya/core/1` session, `kleya` CLI may push a `blake3.sum`-verified capability binary (for example `kleya-noded` or `kleya-spaced`, streaming the binary bytes on a dedicated unidirectional stream following `CoreFrame::InstallCapability` so `FRAME_MAX = 65_536` is never exceeded) or instruct `kleyad` to enable, disable, or stage an update for `/opt/kleya/bin/kleya-<cap>d`:
  - For stateless/reconnectable capabilities (`kleya-noded`), `kleyad` atomically swaps the binary and restarts `kleya-noded.service` (keeping `kleya-noded.previous` and rolling back if the restart fails or the daemon does not register on `kleyad.sock` within 15 seconds). Once the binary has arrived, the installation and its rollback run to the end also when the session ends first, even if a revocation ended it. Only the end of `kleyad` itself cuts them short.
  - A rollback puts the previous binary back, restarts the unit again, also when the first restart failed, waits up to `CAPABILITY_ROLLBACK_SETTLE` (3 seconds) for it to register, and then asks systemd whether the unit runs. The answer is `io` in every case, and `kleyad` logs it too, since the controller may be gone. It says `rolled back` only if the restart succeeded and the unit still runs after that wait. Otherwise it begins with the state of the unit: running, not running, or unknown. If there is no previous binary, or it cannot be put back, the pushed one stays, the unit is not restarted again, and the answer says so together with the state of the unit.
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
- *One replacement at a time.* **Refuse a second pushed binary instead of queueing it.** The wait is at most 83 seconds, repeating the command is safe, and a queue would hold the controller past its own limit.
- *`sudo` for restarts only.* **Use the narrow right and no broader one that may exist.** `kleyad` does not enable or disable units through `sudo`, although the stock image of a launched Node would let it. Its behaviour then does not depend on a right that an operator may remove.
- *Enabling what is enabled.* **Ask first, and change only what differs.** systemd refuses `enable` to an unprivileged account even when it would change nothing, which would make every update of a running capability fail at its last step.
- *A failed restart is followed by another.* **Restart with the previous binary before giving up.** `systemctl restart` stops the unit first, so a failure can leave it stopped, and on a Node nothing else would start it.
- *A wait after the rollback.* **Do not trust the restart alone.** `systemctl restart` succeeds as soon as the program is started, so a previous binary that ends at once would be reported as running.
- *`spaces` is enabled by its binary.* **A swapped `kleya-spaced` is a success, and there is no unit to enable.** Pushing it restarts nothing, and which Spaces run is decided by mounting them.
- *The local store decides which Space daemons start.* **`kleyad` starts them with its right to restart a unit, and no unit is enabled.** Enabling one would need a further right on the Node and would have to be undone when the Space is unmounted for good. The store exists for exactly as long as its daemon is needed.

**Open questions**

- Which parts of the handshake and of `InstallCore` must stay fixed from the first stable release, so that later revisions can always be updated?

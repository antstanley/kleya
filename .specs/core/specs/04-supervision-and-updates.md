# 04 — Capability Supervision and Atomic Updates

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core

`kleyad` owns binary verification, atomic replacement, probation rollback for itself, and lifecycle supervision for pluggable capability binaries installed alongside it in `/opt/kleya/bin/` (Linux Nodes) or `~/.local/bin/` / beside `kleya` (workstations).

---

## Independent unit topology

On Linux Nodes, each component runs as its own unprivileged systemd unit owned by the development user (`ec2-user` on AL2023 or the configured service user on bare-metal Linux):

| Unit | Binary | Restart / failure behavior |
|---|---|---|
| `kleyad.service` | `/opt/kleya/bin/kleyad` | Always enabled; `ExecStartPre=/usr/local/libexec/kleyad-restore`, `ExecStopPost=/usr/local/libexec/kleyad-unconfirmed` |
| `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock` |
| `kleya-spaced@<space>.service` | `/opt/kleya/bin/kleya-spaced` | Per-Space template unit enabled per mounted Space; survives `kleyad` and `kleya-noded` restarts and upgrades without dropping its `127.0.0.1` NFSv3 mount |

---

## Atomic updates and capability push (`kleya/core/1`)

- **Frozen `kleyad` self-update exchange (`FF 4B 55 01`).** Preserves Kleya's frozen prefix exchange on `kleya/core/1` before frame parsing: controller sends `FF 4B 55 01`, `kleyad` replies with its target triple, controller streams `(size <= 256 MiB, BLAKE3, revision, binary)`, `kleyad` verifies digest and `kleyad revision`, hard-links `kleyad.previous`, writes `kleyad.pending`, atomically renames `/opt/kleya/bin/kleyad`, and `exec`s in place. A two-minute probation window clears only upon a post-restart paired handshake; failure or early exit restores `kleyad.previous` via `kleyad-restore` and `kleyad-unconfirmed`.
- **Pushing and updating capabilities (`CoreFrame::InstallCapability` / `EnableCapability` / `DisableCapability`).** Over an authenticated `kleya/core/1` session, `kleya` CLI may push a `blake3.sum`-verified capability binary (for example `kleya-noded` or `kleya-spaced`, streaming the binary bytes on a dedicated unidirectional stream following `CoreFrame::InstallCapability` so `FRAME_MAX = 65_536` is never exceeded) or instruct `kleyad` to enable, disable, or stage an update for `/opt/kleya/bin/kleya-<cap>d`:
  - For stateless/reconnectable capabilities (`kleya-noded`), `kleyad` atomically swaps the binary and restarts `kleya-noded.service` (keeping `kleya-noded.previous` and rolling back if it fails to register on `kleyad.sock` within 15 seconds).
  - For stateful mount-holding capabilities (`kleya-spaced`), `kleyad` atomically swaps `/opt/kleya/bin/kleya-spaced` on disk without killing active `kleya-spaced@<space>.service` units; active mounts stay on the running inode until unmounted or explicitly restarted, while new mounts start on the updated binary.
- **Release verification:** All release archive downloads (`kleya-cli-<target>.tar.xz`, `kleyad-<target>.tar.xz`, `kleya-noded-<target>.tar.xz`, `kleya-spaced-<target>.tar.xz`, `kleya-node-<provider>-<target>.tar.xz`, `kleya-enroll-<provider>-<target>.tar.xz`) verify length and `BLAKE3` digest against `blake3.sum` over HTTPS enforcing TLS 1.3 minimum with `X25519MLKEM768` preferred first on `aws-lc-rs`.

---

## Assumptions and open questions

**Assumptions**

- Unlinking or atomically renaming an executable on Linux and macOS leaves already-running processes executing cleanly from their mapped inode until they exit.

**Decisions**

- *Stage-without-kill upgrades for mount-holding capabilities.* **Swap `kleya-spaced` on disk without restarting active Space units.** Prevents `kleya update` or `kleya node update` from returning `EIO` to agents holding open file descriptors on active NFSv3 mounts.
- *15-second registration probation for restarted capabilities.* **Roll back `kleya-<cap>d` to `.previous` if it fails to register on `kleyad.sock`.** Mirrors `kleyad`'s own rollback guarantee without requiring manual SSH recovery.

**Open questions**

- (None at this stage.)

# 01 — Unified Command Tree and Stream Rules

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** cli

Every operator and agent workflow enters through `kleya` ([`crates/kleya-cli/src/clap_args.rs`](../../../crates/kleya-cli/src/clap_args.rs)). Commands are partitioned by whether they require a compute provider plugin so Spaces-only and bare-metal workflows never fail on absent cloud plugins.

---

## Subcommand groups and dependency requirements

| Group | Commands | Needs `kleya-node-<p>`? | Required daemon(s) |
|---|---|---|---|
| **Core daemon** | `kleya daemon status\|stop\|fingerprint` | No | Local `kleyad` |
| **Capabilities (local)** | `kleya cap list\|enable\|disable\|update` | No | Local `kleyad` (for `list`) |
| **Capabilities (remote)** | `kleya cap ... --node HANDLE` | Only if cloud lookup | Local `kleyad` + remote `kleyad` |
| **Compute providers** | `kleya node provider list\|enable\|disable\|update` | No | None |
| **Node lifecycle** | `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` | Yes (for cloud Nodes) | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Nodes execution** | `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Node revocation** | `kleya node revoke HANDLE [--json]` | Only if cloud lookup | Local `kleyad`; the Node is told if it can be reached |
| **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |
| **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE [--ws WS]` | Only if cloud lookup | Local `kleyad` + `kleya-spaced` with bucket access, remote `kleyad` + `kleya-spaced` |
| **Self-update** | `kleya update [--check] [--yes] [--version V] [--pre] [--json]` | No | None (stops idle `kleyad`) |
| **Local helpers** | `kleya config show\|path`, `kleya completions <shell>` | No | None |

---

## Stream and JSON contract

- Result payloads write exclusively to stdout; confirmation prompts, credential consent summaries, fingerprint instructions, and `tracing` logs write exclusively to stderr.
- `--json` emits versioned `CliEnvelope` objects (`{ "version": "1", ... }`) matching [`canonical-types.schema.json`](canonical-types.schema.json) (with `items` for list commands and `data` for single-record commands).
- `kleya node exec`, `kleya node harness`, and `kleya space exec` reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly.
- `kleya space sign-commit` implements `ssh-keygen -Y <sign|verify|check-novalidate|find-principals>` as a thin client over `caps/spaces/<space>.sock`, emitting OpenSSH `SSHSIG` armor on stdout and diagnostics on stderr.
- Text lines, prompts and logs are escaped as described in [Text from other hosts](../../design-guidelines.md#text-from-other-hosts). `--json` writes the same characters as JSON `\u` escapes and loses nothing.
- Child bytes are written unchanged, including any control sequences: `kleya connect`, `kleya node exec`, `kleya node harness`, the step output of `kleya node apply`, and `kleya space exec`. An operator who does not trust the program on the other end redirects its output to a file.
- `kleya` validates a frame when it receives it: every `NodeFrame`, `BusResponse` (including the `CoreFrame` of a remote `kleyad`), `SpaceIpcResponse` and `NodeProviderResponse`. An invalid frame ends the command with `Io` (74), and is not taken for a daemon that is not running. Where a command goes on without the peer's consent, it counts as no confirmation: `kleya terminate` asks whether edits may be lost, and `kleya node revoke` exits with `76`. If the answer of a compute provider to `launch` or `terminate` is missing or invalid, the message says that the Node may be running or gone all the same.

---

## Node revocation

`kleya node revoke HANDLE [--json]` stops this host trusting a Node. It needs only the local `kleyad`; the Node may be offline. It also accepts a handle that is already revoked, which is how the notice to the Node is retried. A handle that is still `pending` here is revoked if `kleyad` has already paired it.

1. Mark as `revoked` every `paired` binding in `~/.config/kleya/bindings/` with the same `node_endpoint`.
2. Send `RevokeHost` to `kleyad`, starting it if needed, and print `revoked node '<host_id>' (closed <N> sessions)`. This happens even if step 1 failed.
3. Unless `revoke_acknowledged` is already set, send the notice (`CoreFrame::Revoke`). On success, store the updated binding and print `node acknowledged the revocation`.

| Outcome | stdout | Exit |
|---|---|---|
| Revoked here, and the Node acknowledged now or earlier | Both lines | `0` |
| Revoked here, but the Node did not acknowledge | First line only | `76` (`RevokeNotAcknowledged`) |
| A binding could not be stored, or `kleyad` did not confirm | First line only if `kleyad` confirmed | `74` (`Io`) |
| The Node was never paired | None | `2` (`ConfigInvalid`) |

If Spaces are configured on this host, stderr also says, for every outcome except `2`, that the Node's Space grants are still valid unless they were revoked separately, and names `kleya space revoke <space> --node HANDLE`. For `76`, stderr gives the reason, says that this host no longer trusts the Node, and names the command to repeat. For `74`, stderr says which step failed. If `kleyad` did not confirm, it also says that sessions may still be open and that `kleya daemon stop` closes them. With `--json`, stdout carries one `NodeRevocation` in a `data` envelope for the first two outcomes and nothing otherwise.

If a binding could not be stored, the notice is not sent. The operator repeats the command, which does what is still missing.

Writes to the binding store take an exclusive lock on `bindings/lock` and never replace a `revoked` binding with another state under the same `nonce`. A command that was running when the Node was revoked cannot restore it.

---

## Assumptions and open questions

**Assumptions**

- Operators installing `kleya` on remote Nodes also have `/usr/local/bin/kleya` available so coding agents running inside a Node can invoke `kleya space status`, `kleya space artifact publish`, `kleya space verify-commit`, and `kleya space sign-commit` directly.

**Decisions**

- *Rename `kleya remote` to `kleya node` and drop legacy SSH/template verbs.* **Align CLI verbs with the `Nodes` capability name and remove SSH-only surface.** Eliminates duplicate launch/connect paths and keeps CLI help focused on Kleya's post-quantum transport and capabilities.
- *Separate exit code for an unacknowledged revocation.* **`76`, not `0` or `74`.** A script must be able to tell "this host no longer trusts the Node" from "nothing is certain", and must not read a partial result as complete.

**Open questions**

- (None at this stage.)

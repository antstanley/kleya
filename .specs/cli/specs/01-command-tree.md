# 01 — Unified Command Tree and Stream Rules

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli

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
| **Nodes execution** | `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update\|revoke` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |
| **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |
| **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE [--ws WS]` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-spaced` |
| **Self-update** | `kleya update [--check] [--yes] [--version V] [--pre] [--json]` | No | None (stops idle `kleyad`) |
| **Local helpers** | `kleya config show\|path`, `kleya completions <shell>` | No | None |

---

## Stream and JSON contract

- Result payloads write exclusively to stdout; confirmation prompts, credential consent summaries, fingerprint instructions, and `tracing` logs write exclusively to stderr.
- `--json` emits versioned `CliEnvelope` objects (`{ "version": "1", ... }`) matching [`canonical-types.schema.json`](canonical-types.schema.json) (with `items` for list commands and `data` for single-record commands).
- `kleya node exec`, `kleya node harness`, and `kleya space exec` reserve stdout exclusively for child bytes and return child exit status (or `128 + signal`) directly.
- `kleya space sign-commit` implements `ssh-keygen -Y <sign|verify|check-novalidate|find-principals>` as a thin client over `caps/spaces/<space>.sock`, emitting OpenSSH `SSHSIG` armor on stdout and diagnostics on stderr.

---

## Assumptions and open questions

**Assumptions**

- Operators installing `kleya` on remote Nodes also have `/usr/local/bin/kleya` available so coding agents running inside a Node can invoke `kleya space status`, `kleya space artifact publish`, `kleya space verify-commit`, and `kleya space sign-commit` directly.

**Decisions**

- *Rename `kleya remote` to `kleya node` and drop legacy SSH/template verbs.* **Align CLI verbs with the `Nodes` capability name and remove SSH-only surface.** Eliminates duplicate launch/connect paths and keeps CLI help focused on Kleya's post-quantum transport and capabilities.

**Open questions**

- (None at this stage.)

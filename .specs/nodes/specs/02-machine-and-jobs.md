# 02 — Machine Settings, Jobs and Terminal Adapters

**Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** nodes

`kleya-noded` owns persistent `RemoteMachine` configuration, snapshot `RemoteJob` execution, and external `TerminalAdapter` creation using the canonical schemas in [`../../canonical-types.schema.json`](../../canonical-types.schema.json).

---

## Machine settings (`RemoteMachine`)

`RemoteMachine` is a full replacement document (`<= 1 MiB`, strict UTF-8 JSON, no unknown fields, duplicate keys, or NULs). Omitted `cwd` means home, `env` and `files` default to empty, absent/null `terminal` means none, and absent/null `memory` means that a session has [the usual limit](03-process-io-and-terminals.md#control-groups-and-memory). `memory` is a size such as `"8GiB"` and applies to sessions that start later. A Node that cannot limit memory refuses the whole document. Managed file keys require a literal `.config/` prefix under the development user's home (excluding Kleya state) and reject absolute paths, traversal, symlinks, and unmanaged collisions. `kleya-noded` verifies `Payload.blake3`, stages privately, checks existing managed file digests against local edits, writes owner-only replacements, removes omitted unchanged managed files, journals transitions for crash rollback before serving work, and activates the revision by content digest across reboots. A document that manages a file into which the [Library](../../changes/2026-12-26-node_library.md#specsnodesspecs06-librarymd-add-new-page) of the Node has written, or that moves the configuration directory of one of its harnesses, is refused before anything is changed. The Library is not part of `RemoteMachine` and stays attached when settings are replaced.

## Job execution (`RemoteJob`)

`RemoteJob` (`<= 64 KiB` JSON plus optional relative regular script `<= 1 MiB`) verifies declared lengths and 64-hex `BLAKE3` digests (`Payload.blake3`) before staging. Omitted `cwd` inherits active machine `cwd` or home, resolved strictly within home with no symlink escape. Steps execute with `HOME`, `USER`, `LANG`, and tool `PATH` (never inheriting controller, SSH, AWS, or session credentials), and with the secrets that the operator names with [`--preset`](../../11-credentials-and-sso.md#secrets-for-programs) for this run. A `RemoteJob` cannot name a secret itself. The optional script runs via `/bin/bash -e`, followed by `RemoteArgv` entries in order with stdin closed. Stop at first failure and clean up staged inputs.

## Terminal adapters (`TerminalAdapter`)

A `TerminalAdapter` in `RemoteMachine` launches a remote terminal executable via literal argv (never through a shell), returning either a one-line reference or a Rex JSON session ID within 30 seconds (`<= 64 KiB` output, no control characters). On the controller side, `kleya node terminal HANDLE --local-adapter FILE -- PROGRAM [ARG...]` reads a trusted local adapter JSON (`<= 1 MiB`) and spawns the local terminal running `kleya node harness --pty` pinned to the resolved provider context, immutable host ID, and verified scope (`--expected-account` and `KLEYA_EXPECTED_ACCOUNT`).

With `--preset`, a remote adapter gets the secrets in its environment, and it depends on the adapter whether the program in the terminal gets them. A terminal server that the adapter starts keeps them for its later sessions. With `--local-adapter`, `kleya` passes the options on to the `kleya node harness --pty` that it starts in the local terminal, and sends nothing itself. It only checks before that each secret has a source.

---

## Assumptions and open questions

**Assumptions**

- Optional external terminals such as Rex are installed independently on the target host before `kleya node terminal` invokes them.

**Decisions**

- *Preserve `RemoteMachine`, `RemoteJob`, and `TerminalAdapter` schemas verbatim.* **Keep existing validated document shapes unchanged across the `kleya-noded` extraction.** Avoids gratuitous churn for operator JSON files while isolating execution in `node-daemon`.

**Open questions**

- (None at this stage.)

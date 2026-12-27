# 01 — Protocol, Replay Protection and Readiness

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** nodes

On startup `kleya-noded` connects to `kleyad.sock`, completes `BusHello { ipc_version: 1, client_kind: "capability", revision }`, and sends `RegisterCapability { capability: "nodes", instance: "default", alpn: "kleya/node/1", route_key: null, auth_policy: "paired-controller-only", control_socket: "<run>/caps/nodes/default.sock", revision, ipc_version: 1 }`. If `kleyad` restarts, `kleya-noded` reconnects with jittered backoff (200 ms to 2 s) and re-registers automatically.

---

## Stream roles and control framing (`kleya/node/1`)

Each accepted `BusResponse::SessionOpened` on `kleya/node/1` comes from a peer that `kleyad` has post-quantum-authenticated as this host's controller, against the `paired` `HostBinding` in `binding.json`. The first bidirectional stream (claimed via `BusResponse::StreamReady` on `kleyad-streams.sock`) carries four-byte big-endian length-prefixed UTF-8 JSON `NodeFrame` messages capped at `64 KiB` (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, `store`, `library-attach`, `library-detach`, or `library-status`), preceded by one-byte-length build revision verification (refusing mismatched `kleya` / `kleya-noded` revisions unless `KLEYA_ALLOW_REVISION_MISMATCH=1`). Dedicated unidirectional streams claimed from `kleyad-streams.sock` carry a leading role byte:

| Role | Direction | Purpose |
|---|---|---|
| `1` (`INPUT`) | Controller → Node | Foreground program stdin / PTY keystrokes |
| `2` (`OUTPUT`) | Node → Controller | Foreground program stdout / merged PTY output |
| `3` (`STDERR`) | Node → Controller | Foreground program stderr (pipe mode) |
| `4` (`MACHINE`) | Controller → Node | `RemoteMachine` JSON document (`<= 1 MiB`) |
| `5` (`JOB`) | Controller → Node | `RemoteJob` JSON document (`<= 64 KiB`) |
| `6` (`SCRIPT`) | Controller → Node | Optional `RemoteJob` Bash script (`<= 1 MiB`) |
| `7` (`FETCH`) | Node → Controller | `copy` regular file bytes from Node |
| `8` (`STORE`) | Controller → Node | `copy` regular file bytes to Node |
| `9` (`LIBRARY`) | Controller → Node | Bundle of a [Library](../../changes/2026-12-26-node_library.md#specsnodesspecs06-librarymd-add-new-page) (`<= 16 MiB`) |

A `library-*` request is answered with `NodeFrame::Library`, which carries a `LibraryReport`, or with `Invalid` or `Failed`. `Invalid` means that the bundle breaks a rule or does not match its size or digest. A request that is refused because of conflicts or changed items gets a `Library` frame with the outcome `refused`, which names them in the state `conflict`, `modified` or `missing`. After a `Library` frame of any outcome, the session can take another request.

Both ends validate every `NodeFrame` they receive and end the session if one is invalid. A `reason` in `Invalid` or `Failed` is 1 to `REMOTE_REASON_CHARS_MAX` (200) characters with no control characters; `kleya-noded` cleans and shortens its reasons to fit. A `reference` in `Created` is not blank and has no control characters. Validation protects the protocol. It does not make text safe to print: `kleya` also escapes what it shows (see [Text from other hosts](../../design-guidelines.md#text-from-other-hosts)).

---

## Replay protection, start semantics and readiness

- **Pipelined readiness and stream-arrival start:** The controller sends `Check` followed immediately by `Start { id, request }` (where `request` is a `NodeRequest`) and waits for `Ready(true)` before opening any data stream. `kleya-noded` answers `Check` first and closes the session without starting work if not ready. An operation is recorded as begun in the 4,096-entry in-memory op-ID replay ring only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, `STORE`, or `LIBRARY`); `Fetch` and `library-status` start nothing on the Node and are never recorded as begun, while `Terminal` and `library-detach` carry no controller stream and begin on read. A duplicate begun op-ID closes the session.
- **Pluggable `NodeReadinessProbe`:** `NodeDaemonConfig.readiness` selects how `Check` evaluates readiness for the host's `NodeKind`:
  - `cloud-init`: verifies `cloud-init status` completed successfully and confirms no OpenSSH listener or unmasked SSH activation unit exists (default on `aws-ec2` Nodes).
  - `immediate`: reports `Ready(true)` immediately once `kleya-noded` is initialized (default on `bare-metal`, `macos`, and `container` Nodes).
  - `command`: executes a configured literal argv probe with a 5-second timeout and maps exit code 0 to `Ready(true)`.

---

## Assumptions and open questions

**Assumptions**

- `kleya-noded` runs under the target development user account with no elevated privileges.

**Decisions**

- *Pluggable readiness probes.* **Replace hardcoded AL2023 `cloud-init` checks with `NodeReadinessProbe` (`cloud-init`, `immediate`, `command`).** Enables bare-metal Linux servers, macOS machines, and containers to run `kleya-noded` identically to cloud VMs.
- *Invalid frames.* **Refused, not repaired.** `kleya-noded` already meets the rules, and there is no older version to support.

**Open questions**

- (None at this stage.)

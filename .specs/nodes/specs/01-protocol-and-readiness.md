# 01 — Protocol, Replay Protection and Readiness

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** nodes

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
| `9` (`LIBRARY`) | Controller → Node | Bundle of a [Library](06-library.md) (`<= 16 MiB`) |

A `library-*` request is answered with `NodeFrame::Library`, which carries a `LibraryReport`, or with `Invalid` or `Failed`. `Invalid` means that the bundle breaks a rule or does not match its size or digest. A request that is refused because of conflicts or changed items gets a `Library` frame with the outcome `refused`, which names them in the state `conflict`, `modified` or `missing`. After a `Library` frame of any outcome, the session can take another request.

`library_env` in `run` adds the [credentials of the attached Library](03-process-io-and-terminals.md#environment-of-programs) to the environment of the program. `kleya node harness` sets it, and so does `kleya launch --connect --space` for its shell. `kleya node exec` does not. `shell` and `terminal` always add them, and a job never does. The field is left out if it is false.

**Order of the revision check.** `kleya` sends only the length of its revision, reads that of the Node, and then sends the rest. A Node of any release sends its own before it needs more than that first byte, so `kleya` always learns it. If the two differ, `kleya` fails with `RevisionMismatch` (74), names both and `kleya node update HANDLE`, and closes the session. `kleya-noded` that refuses a revision first waits until the controller has closed the session, for at most `NODE_REVISION_REFUSAL_SECONDS` (3), so that an older `kleya` receives its revision too.

Both ends validate every `NodeFrame` they receive and end the session if one is invalid. A `reason` in `Invalid`, `Failed` or `Ready` is 1 to `REMOTE_REASON_CHARS_MAX` (200) characters with no control characters; `kleya-noded` cleans and shortens its reasons to fit. A `reference` in `Created` is not blank and has no control characters. Validation protects the protocol. It does not make text safe to print: `kleya` also escapes what it shows (see [Text from other hosts](../../design-guidelines.md#text-from-other-hosts)).

---

## Replay protection, start semantics and readiness

- **Readiness and stream-arrival start:** The controller sends `Check` and `Start { id, request }` (where `request` is a `NodeRequest`), and opens a data stream only after the answer to `Check`. `kleya` sends `Start` after that answer too. `kleya-noded` answers `Check` first. If it is not ready, it reads the next frame and closes the session without starting work, unless that frame is a `Start` with `ignore_readiness` and a `Run` or `Shell` request. That operation then follows the same rules for replay and for its first stream as any other. An operation is recorded as begun in the 4,096-entry in-memory op-ID replay ring only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, `STORE`, or `LIBRARY`); `Fetch` and `library-status` start nothing on the Node and are never recorded as begun, while `Terminal` and `library-detach` carry no controller stream and begin on read. A duplicate begun op-ID closes the session.
- **Pluggable `NodeReadinessProbe`:** `NodeDaemonConfig.readiness` selects how `Check` evaluates readiness for the host's `NodeKind`:
  - `cloud-init`: verifies `cloud-init status` completed successfully and confirms no OpenSSH listener or unmasked SSH activation unit exists (default on `aws-ec2` Nodes).
  - `immediate`: reports `Ready(true)` immediately once `kleya-noded` is initialized (default on `bare-metal`, `macos`, and `container` Nodes).
  - `command`: executes a configured literal argv probe with a 5-second timeout and maps exit code 0 to `Ready(true)`.

### Why a Node is not ready

`Ready(true)` is `Ready { ready: true }`. With `ready: false`, `Ready` also has a `reason` and `is_final`. `reason` follows the rules for reasons above. `is_final` says that the result cannot change without an operator, so waiting is useless. The first check that fails gives the reason:

| Probe | Finding | `reason` | `is_final` |
|---|---|---|---|
| `cloud-init` | No record | `cloud-init has written no record yet` | No |
| `cloud-init` | The record cannot be used | `the cloud-init record cannot be read: <why>` | No |
| `cloud-init` | A stage runs or is still to come | `cloud-init is running: stage '<stage>'`, or `cloud-init is between two stages` | No |
| `cloud-init` | Every stage has ended, and one has errors | `cloud-init failed in stage '<stage>': <first error>` | Yes |
| `cloud-init` | SSH is possible | `SSH is not off: port 22 accepts connections`, `SSH is not off: unit '<unit>' is not masked` or `SSH is not off: kleya-check-ssh failed` | No |
| `cloud-init` | `systemctl` or the table of open ports gives no answer | `SSH cannot be checked: <why>` | No |
| `command` | The program ended | `the readiness command ended with status <n>` | No |
| `command` | It did not end within 5 seconds, or cannot be started | `the readiness command did not end within 5 s` or `the readiness command cannot be started: <why>` | No |

A record can hold an error of any length and content, so `<why>`, `<stage>` and `<first error>` are cleaned and cut like every reason. `is_final` is only ever a hint for waiting: a Node that sets it wrongly delays nothing and gains nothing, because `kleya` ends its own wait and changes nothing on the Node. `kleya` waits for the answer to `Check` for at most `NODE_READY_REPLY_SECONDS_MAX` (45).

`kleya-noded` also logs the reason at `info` whenever it differs from the last one.

---

## Control socket

`<run>/caps/nodes/default.sock` accepts one `NodeControlRequest` for each connection and answers with a `NodeControlReply`. The paired controller reaches it with `CoreFrame::CapabilityControl` over `kleya/core/1`. `health` returns the revision and the state of the Node, as described in [Health](#health). A request that is not valid gets `invalid`, whose reason quotes nothing from the request. No request returns a value that was stored.

`run-credentials` stores a `SessionPacket` under an identifier for one later `Run`, `Shell`, `Terminal` or `Apply`, as described in [Secrets for programs](../../11-credentials-and-sso.md#secrets-for-programs). `kleya-noded` refuses:

- a packet without a value, with a variable that a secret may not have, with two variables of the `agent` preset, or with a value that is blank or has a NUL
- one that has ended, or is larger than `RUN_CREDENTIALS_BYTES_MAX`
- one under an identifier that waits already, and one more than `RUN_CREDENTIALS_MAX`

A request takes its packet when `Start` arrives, after the checks for replay and readiness, so a repeated operation ID takes nothing. The packet is then gone, whatever becomes of the program. If there is none under the identifier, the request fails with `credentials of this run are gone` once its streams are open, and starts nothing. A packet that no request has named after `RUN_CREDENTIALS_SECONDS` is wiped. The allocator of `kleya-noded` wipes all memory of its heap when it is freed, so the copies that it makes to read a packet or to start a program are wiped too.

`library-credentials` stores the values for the MCP servers of the attached [Library](06-library.md) and replaces all earlier ones. `kleya-noded` refuses:

- a request with another digest than that of the attached Library, also while a change of the Library is not completed
- a variable that is not one of this Library's credentials, or a packet without a value
- a value that is blank or has a control character, and for a header also one with `"`, `\`, `$` or `{`
- a packet that has ended, and a request that is larger than `LIBRARY_CONTROL_BYTES_MAX` (32,768 bytes)
- a request that waited longer than `LIBRARY_CONTROL_LOCK_SECONDS` (5) for a change of the Library

`library-credentials-revoke` wipes them, and is `ok` if there are none. It also applies to a `library-credentials` that came before it and still waits. The values are only in memory. `kleya-noded` wipes them when the packet ends, when the Library is detached, replaced by one with another digest or found with a change that is not completed, and when it stops. The end counts by the clock and by the time that has passed, whichever is earlier, so setting the clock back does not make the values last longer.

Processes of the same user on the Node can reach the control socket too. They can replace or wipe the credentials of the Library. They can add a packet for a run, and so fill all places until those are wiped, but no request reads or replaces one. This is no boundary between programs of that user: one that ends `kleya-noded` and takes over its socket gets the packets that are sent from then on, as it could also read them from the program that they are for. `kleya-noded` never learns the name under which the operator keeps a secret, and logs neither an identifier nor a value. In the variables for a Library it sees the names of the server and of its variable or header.

---

## Health

`kleya-noded` measures when it is asked, and keeps nothing. It takes at most `HEALTH_MEASURE_SECONDS` (3), and a value that it does not have by then, or cannot read, is absent from the answer. `volumes` is an empty list then, because every host has a volume.

| Value | Linux | macOS |
|---|---|---|
| Volumes | `statvfs` of the home directory and `/tmp`, each with the number of its device, so that one volume counts once. Free is what an unprivileged user can still write | The same |
| Memory | The tightest of these: `MemTotal` and `MemAvailable` of `/proc/meminfo`, and each control group from that of the measuring process upwards that has a `memory.max` | Total and available memory of the system |
| Load | The first number of `/proc/loadavg`, and the number of processors | The same from the system |
| Readiness | The result of the [probe](#replay-protection-start-semantics-and-readiness), with its reason | The same |
| Work | The number of programs that `kleya node exec`, `kleya node harness` and `kleya connect` have started and that still run (`sessions`) | The same |
| Credentials of the Library | When those for its [MCP servers](../../11-credentials-and-sso.md#credentials-for-the-servers-of-a-library) end, or have ended (`library_credentials_expire_at`). Absent if the Node has got none | The same |
| Clock | The time of the Node when it answers (`measured_at`) | The same |

- **Memory of a control group.** Used is `memory.current` without `active_file`, `inactive_file` and `slab_reclaimable` of `memory.stat`, because the kernel gives these up before it ends a process. What is in a `tmpfs` counts as used. For `kleya-noded` on a launched Node this finds the limit of `kleya.slice`. `kleya status` that runs in a session there finds that of [its session](03-process-io-and-terminals.md). In a container it finds that of the container, where `/proc/meminfo` shows the whole machine.
- **Used above the limit.** A control group can use more than its limit for a moment, for example after somebody has lowered it. It then counts as full. A machine cannot, so `kleya` treats such an answer as not known.
- **Readiness.** The probe is that of `Check`, and it can start the readiness command of the Node. If it takes longer than the limit, the answer has no `readiness`, and `kleya` shows an `unknown` line. The command is then killed, with all that it has started in its process group.
- **A volume that hangs.** `statvfs` runs on a thread of its own, and there is never more than one. A request waits for that of an earlier one, and if it does not end in time, the volumes are absent. No path below the mount of a Space is measured.
- **Credentials that have ended.** `kleya-noded` wipes them and keeps only the time. `kleya library creds revoke`, new credentials, another Library or none, and the end of the daemon drop it. `kleya library status` finds a Library that was changed by other means. If the clock was set back, the time is that of the wiping, and never later than `measured_at`.
- **Clocks that differ.** The Node wipes by its own clock, so `kleya` compares the end with `measured_at` and not with the time of its own host.
- **Limits.** No host has more than `HEALTH_THREADS_MAX` (4,194,304) threads, the most that Linux allows. `kleya` treats a larger load or number of programs as not known.

---

## Assumptions and open questions

**Assumptions**

- `kleya-noded` runs under the target development user account with no elevated privileges.

**Decisions**

- *Pluggable readiness probes.* **Replace hardcoded AL2023 `cloud-init` checks with `NodeReadinessProbe` (`cloud-init`, `immediate`, `command`).** Enables bare-metal Linux servers, macOS machines, and containers to run `kleya-noded` identically to cloud VMs.
- *Invalid frames.* **Refused, not repaired.** `kleya-noded` already meets the rules, and there is no older version to support.

- *Where the reason comes from.* **The probe itself.** A separate command for diagnosis could disagree with the check that refuses the session.
- *A way into a Node that is not ready.* **An explicit flag on two commands.** The controller is already authenticated, and the check protects against using a half-installed Node by accident, not against its owner. A job, a copy or machine settings are not needed to read a log.
- *Which end gives its revision first.* **The Node.** Only `kleya` can say what to do, and Nodes of v0.1.0-rc.8 are in use. Sending one byte first costs no round trip and needs nothing new on the Node.

**Open questions**

- (None at this stage.)

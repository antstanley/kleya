# 03 — Unix-Socket Capability Bus (`v1`)

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** core

`kleya-ipc` defines the versioned local Unix-socket bus (`ipc_version = 1`) connecting `kleya` (CLI), `kleyad` (Core), and pluggable capability daemons (`kleya-noded`, `kleya-spaced`, and future `kleya-<cap>d`). All framing and stream relaying uses 100% safe Rust (`unsafe_code = "forbid"`).

---

## Socket layout and peer security

- **Runtime directory resolution:** `$XDG_RUNTIME_DIR/kleya/` when set and owner-only (`0700`), otherwise `~/.config/kleya/run/` (or `/run/kleya/` on Linux Nodes running `kleyad.service`). If the resolved socket path exceeds the platform `SUN_LEN` bound (103 bytes on macOS, 107 bytes on Linux), fall back automatically to `/tmp/kleya-<uid>/` created with mode `0700` and verified owner UID (never following symlinks).
- **Socket endpoints (all mode `0600`):**
  - `<run>/kleyad.sock` — control RPC socket for CLI commands and capability daemon registration.
  - `<run>/kleyad-streams.sock` — raw data-plane stream bridge socket claimed by single-use 32-byte `StreamClaimToken`s.
  - `<run>/caps/<capability>/<instance>.sock` — capability-owned control socket (for example `caps/nodes/default.sock` or `caps/spaces/<space>.sock`) discovered via `kleyad`'s `ListCapabilities` RPC.
- **Peer credential enforcement:** On every `accept()`, `kleyad` and every capability daemon verify same-UID peer credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS) and close inherited file descriptors above standard error at startup.
- **Accept errors:** A failed `accept()` on any of these sockets never ends a daemon. The listener logs a warning and tries again after 50 ms, doubling the pause up to one second until an `accept()` succeeds. A failure that persists, such as an exhausted descriptor limit, therefore delays new clients but leaves existing sessions alone.
- **Clients that stop reading:** `kleyad` waits at most 30 seconds (`BUS_WRITE_TIMEOUT_SECONDS`) for a client to take a response or notification. Then it logs a warning and closes the connection, which unregisters the client's capabilities and ends their sessions. Notifications about dials of unknown peers therefore cannot pile up in `kleyad` while a capability is stopped. A capability registers again when it runs again.

---

## Control framing and stream-claim protocol

Control connections on `kleyad.sock` exchange four-byte big-endian length-prefixed UTF-8 JSON frames (`FRAME_MAX = 65_536` bytes). Every connection opens with `BusHello { ipc_version: 1, client_kind, revision }`. Unlike `kleya/core/1` over WAN, `kleyad` accepts any peer speaking a supported `ipc_version` (starting at `1`), so `kleya` and `kleyad` can be updated without unmounting Spaces.

A read of a frame that is given up, for example because a terminal changes size or a process ends, must not lose the bytes it has taken. Whoever reads the stream again keeps them in a `FrameReader`, which goes on from there. A connection that several tasks share finishes each request and its reply even if the task that asked is gone. `kleyad` answers `OpenStream` only when the peer lets it open one more stream, and reads no further request on that connection until then. `kleya-spaced` therefore waits at most 30 seconds (`STREAM_OPEN_TIMEOUT`). Then it closes the session, because a late reply could be taken for the one to the next request. It sends `CloseSession` on a connection of its own, which also ends an `OpenStream` that is still waiting.

```text
Capability (kleya-spaced)               kleyad                          Remote Peer (iroh)
─────────────────────────               ──────                          ──────────────────
RegisterCapability(descriptor:          Stores CapabilityDescriptor;
  spaces, kleya/space/1, route_key) ───▶ adds ALPN to Endpoint
                                                                        ◀── QUIC connect(kleya/space/1)
◀─── SessionOpened(session_id, peer,    ◄── accepts QUIC conn & routes
       channel_binding)                     via encrypted 32B route_key
◀─── StreamReady(session_id,            ◄── accepts QUIC stream
       stream_id, uni/bi, claim_token)
Connect kleyad-streams.sock ───────────▶ Validates claim_token (10s TTL)
Send 32-byte claim_token ──────────────▶ Bridges UnixStream ◀═════════▶ QUIC Send/RecvStream
Inner handshake completes
SessionAuthenticated(session_id) ──────▶ Raises the connection's receive limits
```

- **Core control RPCs (`BusRequest` / `BusResponse` in [`canonical-types.schema.json`](canonical-types.schema.json)):**
  - `RegisterCapability` / `UnregisterCapability` — registers a `CapabilityDescriptor` carrying capability name, instance ID, ALPN, optional `route_key`, `CapabilityAuthPolicy`, control socket path, revision, and `ipc_version`; kernel EOF on the registration socket unregisters the capability immediately on crash. The end of a connection ends only the registrations made on it: if one was ended before on another connection, and the next daemon has registered since, that registration and its sessions stay. A session that a capability client dials belongs to the first of its registrations that has not ended.
  - `ListCapabilities` — returns active `CapabilityDescriptor` records (capability name, instance, ALPN, `route_key`, `auth_policy`, control socket, and revision) for `kleya cap list` and CLI command dispatch.
  - `HostInfo` — returns local `EndpointId`, `mldsa65` public key digest, composite `BLAKE3` fingerprint, and `kleyad` revision, and the relay URL and direct socket addresses at which other hosts may reach this one now. `kleya-spaced` publishes them to the other hosts of its Space.
  - `DialPeer` / `CloseSession` — opens or closes a per-ALPN QUIC connection to a remote `EndpointId` (with optional `route_key`, `relay_url`, and `direct_addrs` hints), delivering `BusResponse::SessionOpened` carrying a 32-byte `channel_binding` derived from the QUIC TLS 1.3 exporter (`EXPORTER-kleya-cap-v1`) so `capability-e2e` capabilities bind their inner handshakes to the outer QUIC channel without importing `iroh`. `verified_peer_pqc` in `SessionOpened` is the pinned `node_pqc` when the peer holds the role `node`, and null otherwise. A `HostBinding` holds no post-quantum digest for the controller, so a session opened by this host's controller carries null.
  - `SessionAuthenticated` — tells `kleyad` that the inner handshake of an incoming `capability-e2e` session succeeded. `kleyad` raises the connection's receive limits and stops its 20-second authentication deadline (see [Receive limits before authentication](02-transport-and-alpn-router.md#receive-limits-before-authentication)). Every `capability-e2e` capability must send it, and must send `CloseSession` for a session that it refuses or ends. Only `capability` clients may send it; others get `unauthorized`. An unknown or closed session gets `not-found`. Repeating it, or sending it for a session whose limits are already raised, returns `Ok` and changes nothing.
  - `OpenStream` — requests a new bidirectional or unidirectional QUIC stream on an active session and receives `BusResponse::StreamReady` carrying a single-use 32-byte hex `claim_token` (`StreamClaimToken`, 10-second expiry, single claim, rejected on replay).
  - `RemoteCoreRequest` — lets `kleya` CLI invoke Core control operations (`CoreFrame`) against a remote `kleyad` over a paired `kleya/core/1` session (carrying optional `RemoteCoreOptions` for fingerprint enrollment, target endpoint, provider sealing config, the path of the binary to push, revision mismatch admission for `Park` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`, `CapabilityControlReply`, or `Error`, plus `node_revision`, the revision the Node's `kleyad` announced on that session or `unknown`, and any updated `HostBinding`). In particular, `CoreFrame::CapabilityControl { capability, instance, payload_b64 }` instructs the remote `kleyad` to forward an opaque payload (capped at `FRAME_MAX`) verbatim to the registered capability's `0600` control socket (`<run>/caps/<capability>/<instance>.sock`) and return the raw reply in `CoreFrame::CapabilityControlReply` without parsing or decrypting capability data. If the instance is not registered, the answer is `not-found`, except for a Space that has a local store on the Node: its daemon should run, so the answer is `io` and says that edits may exist there only. `CoreFrame::Revoke` is accepted only for a binding that `RevokeHost` has already revoked. Every other frame is refused with `unauthorized` for a revoked binding.
  - `RevokeHost` — revokes a `HostBinding` on this host: stores the revocation, closes every session with the Node, and returns `BusResponse::HostRevoked` with the stored binding and the number of connections closed. It never contacts the Node. Repeating it is safe. See [Revocation](01-identity-and-enrollment.md#revocation).
  - `ControllerRevoked` — a notification of `kleyad` on a Node to each registered capability with the policy `paired-controller-only`: this host's controller has revoked it. It has no fields and gets no answer. `kleyad` also sends it directly after the `Ok` to such a registration while `binding.json` is `revoked`, so a capability that was stopped learns it too. Other capabilities never get it, and so need no new build.
- **Response validation:** `kleya` validates every `BusResponse` before using it, because `RemoteCoreReply` carries a `CoreFrame` that the remote `kleyad` wrote. A `CoreFrame::Error` reason is 1 to `REMOTE_REASON_CHARS_MAX` (200) characters with no control characters. In `CoreFrame::Capabilities`, each descriptor needs a valid instance and revision and a non-empty, NUL-free control socket path. The path length is not checked against the local `SUN_LEN`: it belongs to the remote platform, and a valid Linux path can exceed the macOS bound. A `BusResponse::Error` without a reason is accepted, because its code already says what failed.
- **Failed remote requests.** When no `RemoteCoreReply` can be given, the error code says what the Node may have done:
  - `unauthorized` — the binding is revoked, another pairing has replaced it under the same handle, or the handshake was refused: a wrong proof, signature, fingerprint or frame, or nothing to check a new Node against.
  - `invalid` — the request is malformed, or the provider plugin on this host did not seal the secret for a Node that a launch has left pending, for example without credentials. The Node was not asked. The reason names the plugin and its message. If the plugin could not be started or gave no valid answer, the code is `io`. `kleya` recognizes this reason by its beginning, `PAIRING_NOT_PREPARED`, and adds that `--profile` and `--region` of the launch are needed again.
  - `io` — the Node cannot have acted on the request. The connection was lost or a time limit passed during the handshake, or the frame or the pushed body was not completely handed to the connection.
  - `revision-mismatch` — the `kleyad` of the Node has another revision and was not asked. The exit code is that of `io` (74).
  - `no-answer` — no connection with the Node was reached in time, so it cannot have acted on the request. The exit code is that of `io` (74), and `kleya` says that the Node did not answer.
  - `stale` — the frame, and for a push the whole body, was handed to the connection, but no answer came. The Node may have acted on it.
- **Per-stream bridging invariants:** Each QUIC stream bridges 1:1 to a dedicated `UnixStream` on `kleyad-streams.sock` using 256 KiB copy buffers with natural Tokio backpressure. Closing either side propagates FIN/RESET immediately without disturbing sibling streams or the control connection. A relay of an incoming `capability-e2e` session that ends before `SessionAuthenticated` ends with it, and the capability reads the end of the stream.

---

## Clients that leave

A client has left once it can neither send nor receive: it has closed its connection or ended. `kleyad` finds this out from the state of the socket and reads nothing for it. A client that has only closed its writing half still waits for its answer and gets it, and what a client has sent beyond its request is read when its turn comes.

If a client leaves before `kleyad` has answered its request, the request ends where it waits. It gives back its turns and its place (see [Requests at the same time](02-transport-and-alpn-router.md#inbound-dial-fairness-and-connection-parking)), and closes the connections and streams that it had opened. A part that has begun and must not stop half way is completed first. The requests that the client had sent after this one are then still carried out, each in the same way.

| Request | When its client leaves before the answer |
|---|---|
| `RegisterCapability`, `UnregisterCapability`, `ListCapabilities`, `HostInfo`, `SessionAuthenticated`, `CloseSession` | Never waits, so it is completed. What the client had registered then goes with it |
| `DialPeer` | Ends. A session that had already opened is closed |
| `OpenStream` | Ends. A session of `kleya` is closed with its client, and a capability daemon closes its own. A stream that nobody claims is given up after 10 seconds |
| `RevokeHost` | Completed |
| `RemoteCoreRequest`, until its session with the Node is there | Ends, whatever its frame is, except for the next two rows. It has changed nothing on the Node |
| `RemoteCoreRequest` that enrolls a Node, or recovers an enrollment | From the moment at which this host stores the pairing, goes on until the Node has confirmed it or the limit of the handshake has passed. Before that it ends |
| `RemoteCoreRequest` with `Revoke` | Completed, within its limit of 30 seconds |
| `RemoteCoreRequest` with `Park` or `ListCapabilities` | Ends at any time, because these only ask |
| `RemoteCoreRequest` with `EnableCapability`, `DisableCapability` or `CapabilityControl` | Goes on once the session is there, until the Node has answered or 60 seconds have passed. `kleyad` does not read what a `CapabilityControl` carries, so it treats each one as a change |
| `RemoteCoreRequest` with `InstallCore` or `InstallCapability` | The same, within the limit of a push |

## Assumptions and open questions

**Assumptions**

- Single-machine `UnixStream` throughput (3–6 GB/s) provides ample headroom over cross-region and intra-AZ `iroh` QUIC streams.

**Decisions**

- *Versioned `ipc_version` negotiation on local sockets.* **Decouple local IPC compatibility from exact Git revision matching.** Updating `kleya` or `kleyad` never ends a running mount, and new mounts use the updated binary. A release may add a bus message that capabilities must send. A Space mounted before such a release keeps its local mount and its object-store access, but serves no peers until it is unmounted and mounted again.
- *Stream-claim token over `SCM_RIGHTS` FD passing.* **Bridge each QUIC stream to a fresh `UnixStream` claimed by a 32-byte random token.** Preserves `unsafe_code = "forbid"` cleanly across macOS and Linux while leaving `SCM_RIGHTS` / `memfd` negotiable under a future `ipc_version` if a multi-GB/s local-only capability ever requires it.
- *Three meanings for a failed remote request.* **`io` when the Node cannot have acted, `stale` when it may have, `unauthorized` when it is not the paired Node.** `kleya node update` waits for a restart only if one is possible, and does not abandon a good update because one connection was lost.
- *The capability reports authentication.* **Trust the local capability's word.** `kleyad` cannot see the inner handshake, and every process that can open the bus already runs as the same user.
- *Length of a reason.* **Limited to 200 characters for a Node, the limit its daemons already apply; other text only by its frame.** Provider and Space messages can be longer and still useful, and escaped text cannot hide what follows it.
- *A request ends with its client, except for a change that has begun.* **The request itself marks the parts that must be completed.** An interrupted `kleya` would otherwise hold up every later request to its Node, for up to a minute each. A change that stopped half way would be worse than one that nobody hears of.
- *Look at the socket, not at its data.* **Only a connection that is closed in both directions counts.** The end of the data alone means only that the client sends nothing more, and older clients may do so while they wait.
- *Retry `accept` inside the listener.* **Do not leave it to each daemon.** All three daemons then treat the same error in the same way.

**Open questions**

- (None at this stage.)

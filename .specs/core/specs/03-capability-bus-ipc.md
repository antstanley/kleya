# 03 — Unix-Socket Capability Bus (`v1`)

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

`kleya-ipc` defines the versioned local Unix-socket bus (`ipc_version = 1`) connecting `kleya` (CLI), `kleyad` (Core), and pluggable capability daemons (`kleya-noded`, `kleya-spaced`, and future `kleya-<cap>d`). All framing and stream relaying uses 100% safe Rust (`unsafe_code = "forbid"`).

---

## Socket layout and peer security

- **Runtime directory resolution:** `$XDG_RUNTIME_DIR/kleya/` when set and owner-only (`0700`), otherwise `~/.config/kleya/run/` (or `/run/kleya/` on Linux Nodes running `kleyad.service`). If the resolved socket path exceeds the platform `SUN_LEN` bound (103 bytes on macOS, 107 bytes on Linux), fall back automatically to `/tmp/kleya-<uid>/` created with mode `0700` and verified owner UID (never following symlinks).
- **Socket endpoints (all mode `0600`):**
  - `<run>/kleyad.sock` — control RPC socket for CLI commands and capability daemon registration.
  - `<run>/kleyad-streams.sock` — raw data-plane stream bridge socket claimed by single-use 32-byte `StreamClaimToken`s.
  - `<run>/caps/<capability>/<instance>.sock` — capability-owned control socket (for example `caps/nodes/default.sock` or `caps/spaces/<space>.sock`) discovered via `kleyad`'s `ListCapabilities` RPC.
- **Peer credential enforcement:** On every `accept()`, `kleyad` and every capability daemon verify same-UID peer credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS) and close inherited file descriptors above standard error at startup.

---

## Control framing and stream-claim protocol

Control connections on `kleyad.sock` exchange four-byte big-endian length-prefixed UTF-8 JSON frames (`FRAME_MAX = 65_536` bytes). Every connection opens with `BusHello { ipc_version: 1, client_kind, revision }`. Unlike `kleya/core/1` over WAN, `kleyad` accepts any peer speaking a supported `ipc_version` (starting at `1`), allowing `kleya` CLI upgrades without dropping already-mounted `kleya-spaced` daemons.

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
```

- **Core control RPCs (`BusRequest` / `BusResponse` in [`canonical-types.schema.json`](canonical-types.schema.json)):**
  - `RegisterCapability` / `UnregisterCapability` — registers a `CapabilityDescriptor` carrying capability name, instance ID, ALPN, optional `route_key`, `CapabilityAuthPolicy`, control socket path, revision, and `ipc_version`; kernel EOF on the registration socket unregisters the capability immediately on crash.
  - `ListCapabilities` — returns active `CapabilityDescriptor` records (capability name, instance, ALPN, `route_key`, `auth_policy`, control socket, and revision) for `kleya cap list` and CLI command dispatch.
  - `HostInfo` — returns local `EndpointId`, `mldsa65` public key digest, composite `BLAKE3` fingerprint, and `kleyad` revision.
  - `DialPeer` / `CloseSession` — opens or closes a per-ALPN QUIC connection to a remote `EndpointId` (with optional `route_key`, `relay_url`, and `direct_addrs` hints), delivering `BusResponse::SessionOpened` carrying a 32-byte `channel_binding` derived from the QUIC TLS 1.3 exporter (`EXPORTER-kleya-cap-v1`) so `capability-e2e` capabilities bind their inner handshakes to the outer QUIC channel without importing `iroh`. `verified_peer_pqc` in `SessionOpened` is the pinned `node_pqc` when the peer holds the role `node`, and null otherwise. A `HostBinding` holds no post-quantum digest for the controller, so a session opened by this host's controller carries null.
  - `OpenStream` — requests a new bidirectional or unidirectional QUIC stream on an active session and receives `BusResponse::StreamReady` carrying a single-use 32-byte hex `claim_token` (`StreamClaimToken`, 10-second expiry, single claim, rejected on replay).
  - `RemoteCoreRequest` — lets `kleya` CLI invoke Core control operations (`CoreFrame`) against a remote `kleyad` over a paired `kleya/core/1` session (carrying optional `RemoteCoreOptions` for fingerprint enrollment, target endpoint, provider sealing config, the path of the binary to push, revision mismatch admission for `Park` and `InstallCore`, and direct address hints) and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Parked`, `Capabilities`, `CapabilityControlReply`, or `Error`, plus `node_revision`, the revision the Node's `kleyad` announced on that session or `unknown`, and any updated `HostBinding`). In particular, `CoreFrame::CapabilityControl { capability, instance, payload_b64 }` instructs the remote `kleyad` to forward an opaque payload (capped at `FRAME_MAX`) verbatim to the registered capability's `0600` control socket (`<run>/caps/<capability>/<instance>.sock`) and return the raw reply in `CoreFrame::CapabilityControlReply` without parsing or decrypting capability data. `CoreFrame::Revoke` is accepted only for a binding that `RevokeHost` has already revoked. Every other frame is refused with `unauthorized` for a revoked binding.
  - `RevokeHost` — revokes a `HostBinding` on this host: stores the revocation, closes every session with the Node, and returns `BusResponse::HostRevoked` with the stored binding and the number of connections closed. It never contacts the Node. Repeating it is safe. See [Revocation](01-identity-and-enrollment.md#revocation).
- **Failed remote requests.** When no `RemoteCoreReply` can be given, the error code says what the Node may have done:
  - `unauthorized` — the binding is revoked, or the handshake was refused: a wrong proof, signature, fingerprint or frame, or nothing to check a new Node against.
  - `io` — the Node cannot have acted on the request. No session was reached, the connection was lost or a time limit passed during the handshake, the revisions differ, or the frame or the pushed body was not completely handed to the connection.
  - `stale` — the frame, and for a push the whole body, was handed to the connection, but no answer came. The Node may have acted on it.
- **Per-stream bridging invariants:** Each QUIC stream bridges 1:1 to a dedicated `UnixStream` on `kleyad-streams.sock` using 256 KiB copy buffers with natural Tokio backpressure. Closing either side propagates FIN/RESET immediately without disturbing sibling streams or the control connection.

---

## Assumptions and open questions

**Assumptions**

- Single-machine `UnixStream` throughput (3–6 GB/s) provides ample headroom over cross-region and intra-AZ `iroh` QUIC streams.

**Decisions**

- *Versioned `ipc_version` negotiation on local sockets.* **Decouple local IPC compatibility from exact Git revision matching.** Upgrading `kleya` CLI or `kleyad` on disk never breaks communication with running `kleya-spaced` mounts; new mounts adopt the updated binary cleanly.
- *Stream-claim token over `SCM_RIGHTS` FD passing.* **Bridge each QUIC stream to a fresh `UnixStream` claimed by a 32-byte random token.** Preserves `unsafe_code = "forbid"` cleanly across macOS and Linux while leaving `SCM_RIGHTS` / `memfd` negotiable under a future `ipc_version` if a multi-GB/s local-only capability ever requires it.
- *Three meanings for a failed remote request.* **`io` when the Node cannot have acted, `stale` when it may have, `unauthorized` when it is not the paired Node.** `kleya node update` waits for a restart only if one is possible, and does not abandon a good update because one connection was lost.

**Open questions**

- (None at this stage.)

# 02 — Transport, Per-ALPN Isolation and Peer Routing

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

`kleya-net` binds a single `iroh` 1.7 `Endpoint` per host and multiplexes multiple capability ALPNs over that UDP binding without cross-capability flow-control interference.

---

## Responsibilities

1. Bind one `iroh` 1.7 `Endpoint` (`presets::N0` relay-only discovery) with `64 MiB` stream receive window, `136 MiB` connection receive window, `128 MiB` send window, and a three-second endpoint close drain bound.
2. Accept all registered capability ALPNs (`kleya/core/1`, `kleya/node/1`, `kleya/space/1`, `kleya/cap/<name>/1`), refusing unregistered ALPNs in the QUIC handshake before any stream opens.
3. Maintain separate QUIC connections per `(peer, alpn)` pair so bulk Space chunk transfers never starve interactive Node PTYs or Core heartbeats.
4. Defend incoming dials with source-fairness queuing and QUIC Retry validation, and maintain up to 16 parked controller sessions with 10-second heartbeats and 30-second silence timeouts.

---

## Inbound dial fairness and connection parking

- **Held-dial admission and DoS fairness.** While no session waiter claims incoming dials, `kleyad` retains up to 256 unanswered dials (none past the 6-second dial bound) classified by unauthenticated source (relay-vouched `EndpointId`, direct IPv4 address after QUIC Retry validation, or direct IPv6 `/48` after QUIC Retry validation), evicting the oldest dial from the source holding the most when full. Greeting concurrency caps at 64 simultaneous greetings (10-second hello bound, 256 initial burst then one per 16 ms), prioritizing paired relayed dials and non-stalled sources with fewer than 16 active greetings.
- **Session parking (`kleya/core/1` and `paired-controller-only` capabilities).** `kleyad` caches up to 16 idle authenticated sessions and exits after 15 minutes of inactivity on workstations when no capability holds an active mount or registered daemon (remaining resident while any capability such as `kleya-spaced` is registered, or permanently under `kleyad.service` on Nodes). Before handing a parked session to a caller, `kleyad` probes with `Park` / `Parked` (3-second bound), replacing a silent session with a new one and draining closed connections within 3 seconds.
- **Revision admission.** Both ends of `kleya/core/1` announce their build revision before `Hello`. A controller refuses a paired Node that announces another revision, and the error names both revisions and `kleya node update HANDLE`. A `RemoteCoreRequest` with `allow_revision_mismatch` is admitted. The option is valid only with `CoreFrame::Park` and `CoreFrame::InstallCore`, completes the same handshake, and its session is closed after that frame instead of parked. `KLEYA_ALLOW_REVISION_MISMATCH=1` in the environment of the local `kleyad` admits every frame and is for development. The revocation notice (see [Revocation](01-identity-and-enrollment.md#revocation)) is also sent to a Node of any revision. It does not use the option, and its limit is 30 seconds in all.
- **Binary pushes.** While a controller sends the body of `InstallCore` or `InstallCapability`, it also listens for the answer. A Node may refuse before it has the whole body. Its `CoreFrame::Error` then ends the transfer and is the result of the request, also when the Node has already stopped the body stream. A controller waits up to `BINARY_PUSH_EXCHANGE_SECONDS_MAX` (1,020) for a push in all, at most 60 of them after the Node stopped the stream, and 60 seconds for any other frame. A push does not hold the lock that serializes session setup, so requests to other Nodes proceed while it runs. A session that carried a push is closed afterwards, not parked.
- **Peer-to-peer `N:N` dialing (`capability-e2e`) and multi-instance `route_key` multiplexing.** Any registered capability with `CapabilityAuthPolicy` `"capability-e2e"` (such as `kleya-spaced`) may instruct `kleyad` to dial arbitrary peers via `DialPeer { peer, alpn, route_key, relay_url, direct_addrs }`. `kleyad` applies the explicit relay and direct-address hints to `EndpointAddr` to avoid pkarr lookup delays and opens a dedicated QUIC connection on `alpn`. Single-instance capabilities (`kleya-noded`) register `route_key = null` (at most one registrant per ALPN, zero extra wire bytes). Multi-instance capabilities (such as multiple mounted `kleya-spaced@<space>` daemons sharing ALPN `kleya/space/1`) register an opaque 32-byte `route_key` (`Blake3Digest`), which `kleyad` writes/reads as a 32-byte prefix inside the encrypted QUIC 1-RTT control stream to route incoming sessions to the exact registrant without exposing instance identity in plaintext ALPN or parsing capability payloads.
- **Peer roles.** `kleyad` keeps one registry of authenticated `kleya/core/1` sessions. Each entry holds the connection and the peer's role: `controller` if this host ran the Node side of the handshake with its own `binding.json`, or `node` if this host ran the controller side. A `node` entry also holds the pinned `node_pqc`. A peer may hold both roles through separate sessions, and neither role implies the other. An entry belongs to one session, is removed only by that session or by a revocation, and counts only while its connection is open.
- **Controller-only policy enforcement (`paired-controller-only`).** For capabilities registered with `CapabilityAuthPolicy` `"paired-controller-only"` (such as `kleya-noded`), `kleyad` admits an incoming peer only while that peer holds the role `controller`. It closes any other connection before notifying the capability, including one from a Node this host controls. The role check, the revoked check and the insertion into the session table happen under one lock, which revocation also takes.
- **Revoked Nodes.** Before it accepts connections, `kleyad` loads the records in `bindings/<provider>/<64-hex>.json`, ignoring other file names. An endpoint with a `revoked` record and no `paired` record is refused on every capability ALPN, including `capability-e2e`: incoming connections are closed and `DialPeer` returns `unauthorized`. `DialPeer` checks again when the dial completes. The one exception is a peer that currently holds the role `controller`. Connections on `kleya/core/1` still enter the held queue, where only a revocation notice or a new enrollment can use them. A record that cannot be read stops startup with an error that names the file, because `kleyad` could not tell which endpoint to refuse.
The revocation notice (see [Revocation](01-identity-and-enrollment.md#revocation)) is also sent to a Node of any revision. It does not use the option, and its limit is 30 seconds in all.

---

## Assumptions and open questions

**Assumptions**

- `iroh` 1.7 supports opening concurrent QUIC connections with distinct ALPNs between the same pair of `EndpointId`s over one UDP socket.
- Closing a connection acts locally: its pending operations fail at once, and nothing waits for the peer.

**Decisions**

- *Per-ALPN QUIC connections over shared connection multiplexing.* **Give each `(peer, alpn)` pair its own QUIC connection on the single `iroh::Endpoint`.** Prevents bulk Spaces chunk streams from exhausting the `136 MiB` connection receive window needed by interactive Nodes PTYs while keeping one UDP port and NAT mapping.
- *Dual auth policy (`paired-controller-only` vs `capability-e2e`).* **Enforce Core `HostBinding` authentication ahead of controller-bound capabilities while delegating `N:N` mesh auth to Space-layer `ML-KEM-768` + `k_wire_psk` + `SpaceGrant`.** Keeps `kleyad` zero-knowledge with respect to Space master subkeys and grants while guaranteeing Nodes execution accepts only this host's own controller.
- *A push ends its session.* **Do not park it.** A refused push can leave a body stream open that the next push on that session would mistake for its own.
- *Mismatch admission limited to two frames.* **`Park` and `InstallCore` only.** The CLI needs the Node's revision and the ability to change it. Other requests keep the revision check.
- *Role per session, not per peer.* **Store the role with each authenticated connection.** Two hosts can control each other, and a count per peer cannot say which relationship a session proves.
- *Refuse revoked Nodes on `capability-e2e` too.* **Check the endpoint before the capability's own authentication.** A revoked Node may hold a `SpaceGrant` that has not expired, and would otherwise reopen a session as soon as it was closed.

**Open questions**

- (None at this stage.)

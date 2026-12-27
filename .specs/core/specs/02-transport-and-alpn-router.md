# 02 — Transport, Per-ALPN Isolation and Peer Routing

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

`kleya-net` binds a single `iroh` 1.7 `Endpoint` per host and multiplexes multiple capability ALPNs over that UDP binding without cross-capability flow-control interference.

---

## Responsibilities

1. Bind one `iroh` 1.7 `Endpoint` (`presets::N0` relay-only discovery) with a three-second endpoint close drain bound. Authenticated connections have a `64 MiB` stream receive window, a `136 MiB` connection receive window and a `128 MiB` send window. Incoming connections start with the limits in [Receive limits before authentication](#receive-limits-before-authentication).
2. Accept all registered capability ALPNs (`kleya/core/1`, `kleya/node/1`, `kleya/space/1`, `kleya/cap/<name>/1`), refusing unregistered ALPNs in the QUIC handshake before any stream opens. A registration and the ALPNs that the endpoint accepts change together, so a dial to a listed capability is not refused for its ALPN.
3. Maintain separate QUIC connections per `(peer, alpn)` pair so bulk Space chunk transfers never starve interactive Node PTYs or Core heartbeats.
4. Defend incoming dials with small receive limits, bounded queues that are fair to each source, and QUIC Retry validation, and maintain up to 16 parked controller sessions with 10-second heartbeats and 30-second silence timeouts.

---

## Inbound dial fairness and connection parking

- **Held-dial admission and DoS fairness.** While no session waiter claims incoming dials, `kleyad` retains up to 256 unanswered dials (none past the 6-second dial bound, which a one-second timer enforces even when no other dial arrives) classified by unauthenticated source (relay-vouched `EndpointId`, direct IPv4 address after QUIC Retry validation, or direct IPv6 `/48` after QUIC Retry validation), evicting the oldest dial from the source holding the most when full. Greeting concurrency caps at 64 simultaneous greetings (10-second hello bound, 256 initial burst then one per 16 ms), prioritizing paired relayed dials and non-stalled sources with fewer than 16 active greetings.
- **Session parking (`kleya/core/1` and `paired-controller-only` capabilities).** `kleyad` caches up to 16 idle authenticated sessions and exits after 15 minutes of inactivity on workstations when no capability holds an active mount or registered daemon (remaining resident while any capability such as `kleya-spaced` is registered, or permanently under `kleyad.service` on Nodes). Before handing a parked session to a caller, `kleyad` probes with `Park` / `Parked` (3-second bound), replacing a silent session with a new one and draining closed connections within 3 seconds.
- **Revision admission.** Both ends of `kleya/core/1` announce their build revision before `Hello`. A controller refuses a paired Node that announces another revision, and the error names both revisions and `kleya node update HANDLE`. A `RemoteCoreRequest` with `allow_revision_mismatch` is admitted. The option is valid only with `CoreFrame::Park` and `CoreFrame::InstallCore`, completes the same handshake, and its session is closed after that frame instead of parked. `KLEYA_ALLOW_REVISION_MISMATCH=1` in the environment of the local `kleyad` admits every frame and is for development. The revocation notice (see [Revocation](01-identity-and-enrollment.md#revocation)) is also sent to a Node of any revision. It does not use the option, and its limit is 30 seconds in all.
- **Binary pushes.** While a controller sends the body of `InstallCore` or `InstallCapability`, it also listens for the answer. A Node may refuse before it has the whole body. Its `CoreFrame::Error` then ends the transfer and is the result of the request, also when the Node has already stopped the body stream. A controller waits up to `BINARY_PUSH_EXCHANGE_SECONDS_MAX` (1,020) for a push in all, at most 60 of them after the Node stopped the stream, and 60 seconds for any other frame. A session that carried a push is closed afterwards, not parked.
- **Requests at the same time.** Requests to the same Node wait for each other, except during a push, and requests to different Nodes do not. A Node that does not answer therefore delays nobody else. "The same Node" means the same handle (`provider` and `host_id`) or, if it is known, the same endpoint, because a machine can be paired under two handles. At most `CORE_SETUPS_MAX` (32) requests set up a session at the same time, and further ones wait. A request that finds a parked session needs no place among them. While it waits for a paired Node, a request greets only held connections whose TLS identity is that Node's `node_endpoint`.
  - *Enrollments.* An enrollment has no pinned endpoint yet, so it greets every held connection and closes those of other Nodes. Therefore only one enrollment runs at a time, as two would close each other's connections, and it leaves out the connections of endpoints for which another request is under way or waits at that moment. Once no request wants such an endpoint any more, the enrollment looks at its connections again. It does not leave out every paired endpoint, because a machine can be enrolled again under another name. An enrollment that names its `target_endpoint` waits for other requests to that endpoint first, and then greets it too.
  - *Order.* A request waits first for its handle, then for the endpoint, then for the other enrollments if it is one, and last for a place. Nobody who waits for one of these holds a later one, so they cannot block each other for ever. After each wait it looks again whether the Node was revoked, and does not dial it then. No greeting of a held connection begins more than 15 seconds after the first, nor more than 15 seconds after the wait for an incoming dial began, so that a stranger or a Node that sends one silent connection after another cannot keep a request, and those behind it, for ever. A request that is dropped leaves nothing behind. The request of a local client that has left, such as an interrupted `kleya`, ends and gives back its turns and its place, unless it has begun a change (see [Clients that leave](03-capability-bus-ipc.md#clients-that-leave)).
- **Peer-to-peer `N:N` dialing (`capability-e2e`) and multi-instance `route_key` multiplexing.** Any registered capability with `CapabilityAuthPolicy` `"capability-e2e"` (such as `kleya-spaced`) may instruct `kleyad` to dial arbitrary peers via `DialPeer { peer, alpn, route_key, relay_url, direct_addrs }`. `kleyad` applies the explicit relay and direct-address hints to `EndpointAddr` to avoid pkarr lookup delays and opens a dedicated QUIC connection on `alpn`. Single-instance capabilities (`kleya-noded`) register `route_key = null` (at most one registrant per ALPN, zero extra wire bytes). Multi-instance capabilities (such as multiple mounted `kleya-spaced@<space>` daemons sharing ALPN `kleya/space/1`) register an opaque 32-byte `route_key` (`Blake3Digest`), which `kleyad` writes/reads as a 32-byte prefix inside the encrypted QUIC 1-RTT control stream to route incoming sessions to the exact registrant without exposing instance identity in plaintext ALPN or parsing capability payloads.
- **Peer roles.** `kleyad` keeps one registry of authenticated `kleya/core/1` sessions. Each entry holds the connection and the peer's role: `controller` if this host ran the Node side of the handshake with its own `binding.json`, or `node` if this host ran the controller side. A `node` entry also holds the pinned `node_pqc`. A peer may hold both roles through separate sessions, and neither role implies the other. An entry belongs to one session, is removed only by that session or by a revocation, and counts only while its connection is open.
- **Controller-only policy enforcement (`paired-controller-only`).** For capabilities registered with `CapabilityAuthPolicy` `"paired-controller-only"` (such as `kleya-noded`), `kleyad` admits an incoming peer only while that peer holds the role `controller`. It closes any other connection before notifying the capability, including one from a Node this host controls. The role check, the revoked check and the insertion into the session table happen under one lock, which revocation also takes.
- **Replaced pairings.** Once a handle is enrolled again under a new `nonce`, `kleyad` refuses requests with the old paired binding with `unauthorized`, before it looks for a parked session or dials. The parked sessions of the old pairing end with the enrollment, and with them the role of the old Node. The old binding can still be revoked. A binding of which this host holds no record is used as the request carries it.
- **Revoked Nodes.** Before it accepts connections, `kleyad` loads the records in `bindings/<provider>/<64-hex>.json`, ignoring other file names. An endpoint with a `revoked` record and no `paired` record is refused on every capability ALPN, including `capability-e2e`: incoming connections are closed and `DialPeer` returns `unauthorized`. `DialPeer` checks again when the dial completes. The one exception is a peer that currently holds the role `controller`. Connections on `kleya/core/1` still enter the held queue, where only a revocation notice or a new enrollment can use them. A record that cannot be read stops startup with an error that names the file, because `kleyad` could not tell which endpoint to refuse.

---

## Receive limits before authentication

A peer that has not authenticated can make `kleyad` hold only a small, fixed amount of data on each connection, and one source only a limited number of connections.

**Limits per connection.** The endpoint's default transport configuration is the restricted one, so it applies to every incoming connection. The stream window is fixed when a connection is created and stays at 64 MiB. The connection window is the effective bound.

| Limit | Before authentication | After |
|---|---|---|
| Connection receive window | 64 KiB | 136 MiB |
| Streams the peer may have open | 1 bidirectional, 0 unidirectional | 100 of each kind |
| QUIC datagrams | Disabled | Disabled |

One stream is enough. The Node opens the control stream of `kleya/core/1` and the dialer opens that of `kleya/space/1`, and each handshake completes on that stream.

**When the limits are raised.** `kleyad` raises them once per connection, at the first moment the peer is known:

| Connection | Raised when |
|---|---|
| Incoming `kleya/core/1` | This host has completed the post-quantum handshake and registered the peer's role (see **Peer roles** in [Inbound dial fairness](#inbound-dial-fairness-and-connection-parking)) |
| Incoming, `paired-controller-only` | `kleyad` admits the peer as this host's controller |
| Incoming, `capability-e2e` | The capability sends `SessionAuthenticated` |
| `kleya/core/1` connection of a revocation notice, incoming or dialed | Never. The peer gets no role, and the one stream suffices |
| Other connections that this host dials | From the start. TLS proves that the peer holds the dialed `EndpointId`, and only local requests create these connections |

**Bounded queues.** Each incoming connection that is not yet authenticated occupies one place in one of these queues, unless its `kleya/core/1` handshake is running. A full queue evicts the oldest entry of the source that holds the most, as for held dials, so a flood from one source does not displace others. A one-second timer closes entries that reach the age limit.

| Queue | Places | Age limit |
|---|---|---|
| QUIC handshakes in progress | 256 | 6 seconds |
| Held `kleya/core/1` connections | 256 | 6 seconds |
| `capability-e2e` connections, from the end of the QUIC handshake until `SessionAuthenticated` | 64 | 20 seconds |
| Connections from this host's controller that wait for its previous session to end | 1; a newer connection replaces it | None |

The accept loop decides on each incoming dial without waiting, so dials do not collect inside `iroh`. A connection that finished its QUIC handshake and is then closed for its age or by eviction gets application close code 4. The opening stream and the 32-byte `route_key` must arrive within 5 seconds in total.

**Failed dials of one source.** A connection that ends unauthenticated leaves its queue at once, but `iroh` keeps it for three probe timeouts: about three seconds after a failed QUIC handshake, and up to 60 seconds if the peer delays its acknowledgements. `kleyad` therefore counts, for each source, the incoming dials that end unauthenticated, and every one on `kleya/core/1`. After 1,024 (`FAILED_DIALS_PER_SOURCE_MAX`) in a period of 60 seconds, it ignores further dials of that source until the period is over. A dial that leads to the admission of this host's controller or to `SessionAuthenticated` does not count, and other sources are not affected. `kleyad` counts for at most 4,096 sources at a time.

**Stream relays.** When a session ends before `SessionAuthenticated`, `kleyad` ends the relays of its streams and revokes their unclaimed tokens at once, even if the capability keeps its end of the socket open. The one-second timer frees the streams of revoked and expired tokens. Relays of an authenticated session still deliver what the peer sent before it closed the connection.

**Memory.** The queues hold at most 577 connections. At most `CORE_SETUPS_MAX` + 1 (33) more are in a `kleya/core/1` handshake: one with this host's controller, and one for each request to a Node that sets up a session, including revocation notices. Only local requests take these places. A stranger can occupy no more than the one of an enrollment, because every other request greets its own Node alone. Measured with a release build on Linux x86_64 and glibc:

| State | Resident memory of `kleyad` |
|---|---|
| Idle | 14 to 16 MiB |
| Every queue full and every receive window filled | about 125 MiB |
| One source that dials as fast as it can, on every queue | 260 MiB |
| One source whose QUIC handshakes fail, for example with an ALPN that is not served | 95 MiB |
| 195,000 dials in 300 seconds, each filling its window until it is evicted, without the limit for each source | 513 MiB |
| About 6,900 failed QUIC handshakes per second for 20 seconds, without the limit for each source | 1,767 MiB |

The last two rows stand for a flood from many sources, which the limit for each source does not slow down. Its memory depends on the rate of dials and has no fixed bound. After a flood, the C library keeps most of the freed memory for reuse: the process returned to 30 MiB or less when it was told to release it (`malloc_trim`).

**Second layer.** On Linux Nodes, `kleyad.service` sets `MemoryMax=50%`. If `kleyad` exceeds half of the host's memory for any reason, the kernel ends it and systemd starts it again. Workstations have no such limit.

---

## Assumptions and open questions

**Assumptions**

- `iroh` 1.7 supports opening concurrent QUIC connections with distinct ALPNs between the same pair of `EndpointId`s over one UDP socket.
- Closing a connection acts locally: its pending operations fail at once, and nothing waits for the peer.
- `iroh` 1.7 does not expose its limits on dials that have arrived but have not been accepted (65,536 dials and 100 MiB in total). `kleyad` relies on accepting without delay.
- `iroh` 1.7 picks the connection ID of a Retry packet from 2^24 values without checking that it is free, and does not let `kleyad` choose another generator. If the ID belongs to an open connection, the dial is never answered and ends at the dialer's 30-second idle timeout. This is rare unless a host has hundreds of connections open, and dialing again resolves it.

**Decisions**

- *Per-ALPN QUIC connections over shared connection multiplexing.* **Give each `(peer, alpn)` pair its own QUIC connection on the single `iroh::Endpoint`.** Prevents bulk Spaces chunk streams from exhausting the `136 MiB` connection receive window needed by interactive Nodes PTYs while keeping one UDP port and NAT mapping.
- *Dual auth policy (`paired-controller-only` vs `capability-e2e`).* **Enforce Core `HostBinding` authentication ahead of controller-bound capabilities while delegating `N:N` mesh auth to Space-layer `ML-KEM-768` + `k_wire_psk` + `SpaceGrant`.** Keeps `kleyad` zero-knowledge with respect to Space master subkeys and grants while guaranteeing Nodes execution accepts only this host's own controller.
- *A push ends its session.* **Do not park it.** A refused push can leave a body stream open that the next push on that session would mistake for its own.
- *Mismatch admission limited to two frames.* **`Park` and `InstallCore` only.** The CLI needs the Node's revision and the ability to change it. Other requests keep the revision check.
- *Role per session, not per peer.* **Store the role with each authenticated connection.** Two hosts can control each other, and a count per peer cannot say which relationship a session proves.
- *Refuse revoked Nodes on `capability-e2e` too.* **Check the endpoint before the capability's own authentication.** A revoked Node may hold a `SpaceGrant` that has neither expired nor been revoked, and would otherwise reopen a session as soon as it was closed.
- *One restricted default, raised later.* **Restrict every incoming connection and raise its limits after authentication.** The ALPN and the source are not proof of identity, so neither can select larger limits at the start.
- *Dialed connections keep the full limits.* **Restrict only incoming connections and revocation notices.** A Node opens its output streams to the controller that dialed it, and could not do so on a restricted connection.
- *Evict instead of refusing when a queue is full.* **Drop the oldest entry of the largest source.** Refusing new dials would let a flood lock out the host's own controller.
- *20 seconds for `capability-e2e` authentication.* **Allow the slowest honest peer.** It covers 5 seconds for the `route_key` and 10 for the Space handshake, with 5 to spare.
- *One lock for each Node, not one for all.* **A Node that is switched off delays only requests to itself.** With one lock it held up every other Node for up to 30 seconds. The number of places is a limit on memory, not an order, so a request takes one only when it is its turn.
- *The endpoint has a lock too.* **Two handles of one machine take turns.** The Node greets under one handle only. A request under the other one would otherwise take and close each connection of the Node for as long as it waits.
- *Ignore a source whose dials keep failing.* **Count what ends unauthenticated, for each source.** The queues bound open connections, not those that the QUIC library is still closing. Hosts behind one address share its count, so more than about 100 idle Nodes that reach their controller directly from one address can exceed it. The controller then dials them itself. The cost is that a host which shares its source address with this host's controller can use up the count, and new dials of the controller are then ignored until the period ends. Connections that are already authenticated continue.

**Open questions**

- *Smallest supported Node.* In a test with `MemoryMax=230M`, about half of a host with 512 MiB, a flood from one source still made the kernel end `kleyad`. With `MemoryMax=480M` it did not. Is there a minimum instance size, or should the queues be smaller on small hosts?
- *Memory limit on workstations.* `kleyad` started by `kleya` has no second layer on macOS or Linux. Is one wanted?

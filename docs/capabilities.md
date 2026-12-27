# Capabilities & Plugins

Kleya keeps Core (`kleyad`) intentionally small, cloud-free, and focused exclusively on host identity, post-quantum pairing, and QUIC transport. Every higher-level feature — remote execution, distributed workspaces, cloud provisioning, workload attestation, and custom session brokers — plugs in as an isolated process over strict, versioned local contracts so you can enable only what you need, upgrade components independently, and build your own extensions in any language without recompiling Kleya.

## Two-tier plugin model

Kleya separates extensions into two tiers based on lifetime and security boundary. The foreground `kleya` CLI invokes short-lived **Tier 2** compute (`kleya-node-<p>`) and session-auth (`kleya-auth-<n>`) subprocesses directly over stdio, and talks over owner-only `AF_UNIX` (`kleya-ipc`) to `kleyad`. `kleyad` owns the host's single `iroh` QUIC endpoint and bridges long-running **Tier 1** capability daemons — `kleya-noded` for `kleya/node/1` and `kleya-spaced` for `kleya/space/1` — over `0600` `AF_UNIX` sockets while spawning the boot-once Tier 2 `kleya-enroll-<p>` helper over stdio during cloud secret enrollment.

![Two-tier plugin hierarchy diagram: at the top, kleya CLI connects over AF_UNIX (kleya-ipc) to kleyad Core and spawns two short-lived Tier 2 workstation plugins over stdio — kleya-node compute plugins using stdio JSON-RPC for cloud provisioning and kleya-auth session plugins using two-phase describe and issue commands for credentials. Below kleyad Core (which owns the single iroh QUIC endpoint and kleyad.sock / kleyad-streams.sock), two long-running Tier 1 capability daemons attach over 0600 AF_UNIX v1 — kleya-noded in blue for kleya/node/1 and kleya-spaced in green for kleya/space/1 — alongside the boot-once Tier 2 kleya-enroll helper invoked over stdio JSON-RPC.](assets/capabilities-tiers.svg)

### Built-in capabilities and plugins

| Tier | Pattern | Built-in binary | Protocol / ALPN | Role |
|---|---|---|---|---|
| **Tier 1** | `kleya-<cap>d` | `kleya-noded` (`nodes`) | `kleya/node/1` (`paired-controller-only`) | Remote machine configuration, jobs, PTY/pipe `exec` & `harness`, external terminals, and resumable BLAKE3 file copy. |
| **Tier 1** | `kleya-<cap>d` | `kleya-spaced` (`spaces`) | `kleya/space/1` (`capability-e2e`, `route_key`) | Per-Space loopback NFSv3 mount, encrypted `redb` cache, FastCDC `.spack` S3 sync, and end-to-end PQ peer mesh. |
| **Tier 2** | `kleya-node-<provider>` | `kleya-node-aws` (`aws`) | `node-provider/v1` (stdio JSON-RPC) | Workstation-side cloud compute lifecycle (EC2, SSM, IAM, KMS, STS). |
| **Tier 2** | `kleya-enroll-<provider>` | `kleya-enroll-aws` (`aws`) | `enroll-provider/v1` (one-shot stdio JSON) | Node-side workload identity verification and secret decryption on first boot (`--enrollment secret`). |
| **Tier 2** | `kleya-auth-<preset>` | Built-in `kleya-auth-aws` + adapters | Two-phase CLI (`describe` / `issue`) | Operator session credential brokers for `kleya space creds sync` and `--preset`. |

### Why process isolation matters

- **Failure-domain isolation:** Each Tier 1 capability runs in its own OS process (and on Linux Nodes, its own unprivileged systemd unit: `kleyad.service`, `kleya-noded.service`, `kleya-spaced@<space>.service`). Restarting `kleyad` or `kleya-noded` leaves active `kleya-spaced` loopback NFSv3 mounts running and serving local I/O.
- **Zero-downtime capability updates:** `CoreFrame::InstallCapability` supports two restart modes:
  - `restart-unit` (used by `kleya-noded`): atomically swaps the binary while preserving `<bin>.previous`, restarts the unit (on launched Linux Nodes via `/etc/sudoers.d/90-kleya-restart`; see [Nodes Guide — Letting `kleyad` restart services](nodes.md#letting-kleyad-restart-services)), and rolls back automatically — restoring `<bin>.previous`, restarting again, and reporting unit state — if the capability fails to re-register on `kleyad.sock` within **15 seconds**.
  - `stage-only` (used by `kleya-spaced`): atomically replaces the executable on disk without killing active processes. Running mounts continue executing cleanly from their mapped inode until unmounted, while new mounts adopt the updated binary immediately.
- **Versioned local IPC (`ipc_version = 1`):** Unlike WAN `kleya/node/1` sessions, `kleyad.sock` negotiates `ipc_version` rather than exact Git build revisions so upgrading `kleya` or `kleyad` on disk never breaks communication with running capability daemons.
- **Zero dependency bleed:** `kleyad` links zero cloud SDKs, zero NFS/FUSE crates, and zero database crates. `kleya-net` is the only crate in the workspace that links `iroh`.

## Managing capabilities and plugins

Capabilities are opt-in (`capabilities.auto_install = false` by default). Enable, inspect, update, or disable them locally or on any paired remote Node:

```bash
# List local capabilities and their registered ALPNs / control sockets
kleya cap list
kleya cap list --json

# Enable or disable a Tier 1 capability locally or on a paired Node
kleya cap enable spaces
kleya cap enable spaces --node dev
kleya cap disable spaces --node dev

# Push verified capability updates to a paired Node over kleya/core/1
kleya cap update --node dev

# Manage Tier 2 compute provider plugins
kleya node provider list
kleya node provider enable aws
kleya node provider disable aws
kleya node provider update
```

When a first-party binary is missing from `capabilities.bin_dir`, `enable` downloads `<package>-<target>.tar.xz` (for example `space-daemon-<target>.tar.xz` or `kleya-node-aws-<target>.tar.xz`) over HTTPS enforcing TLS 1.3 with `X25519MLKEM768` preferred first and verifies its `BLAKE3` digest against `blake3.sum` (zero SHA-256 fallback). On remote Nodes (`--node`), `kleya` verifies target architecture compatibility and streams the binary over `kleya/core/1` (`CoreFrame::InstallCapability`).

### Trusted `bin_dir` security policy

`kleya` and `kleyad` never execute capabilities or plugins from arbitrary `PATH` entries. Executables are discovered strictly inside `capabilities.bin_dir` (defaulting to the canonical directory containing `kleya`, falling back to `~/.local/bin`, or `/opt/kleya/bin` on Linux Nodes). Before spawning any binary, Kleya checks:

1. `bin_dir` is an absolute, non-symlink directory owned by the effective UID or `root`, with no group or world write bits (`mode & 0o022 == 0`).
2. The executable name is a plain filename (no `/`, `\`, `..`, or NUL bytes), points to a non-symlink regular file inside `bin_dir`, is owned by the effective UID or `root`, has `mode & 0o022 == 0`, and has at least one execute bit (`mode & 0o111 != 0`).

---

## Reference: Building a custom Tier 1 capability

You can implement a new Tier 1 capability daemon (`kleya-<name>d`) in Rust (reusing `crates/kleya-ipc`) or any language that can speak length-prefixed JSON over Unix domain sockets. Because `kleyad` owns the single `iroh` `Endpoint` and bridges QUIC streams over `kleyad-streams.sock`, your capability gets NAT traversal, relay fallback, per-ALPN flow-control isolation, and optional Core host authentication without importing `iroh`.

### 1. Naming and validation rules

Every identifier sent on `kleyad.sock` must satisfy the workspace schema in [`.specs/canonical-types.schema.json`](../.specs/canonical-types.schema.json):

| Field | Pattern / bounds | Example |
|---|---|---|
| `capability` (`CapabilityName`) | `^[a-z][a-z0-9-]{0,31}$` (1–32 bytes) | `metrics`, `port-fwd` |
| Binary filename | `kleya-<capability>d` inside trusted `bin_dir` | `kleya-metricsd` |
| `instance` | `^[a-z0-9][a-z0-9_-]{0,62}$` (1–63 bytes) | `default`, `prod-eu` |
| `alpn` (`AlpnName`) | `^kleya/(core\|node\|space\|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$` (1–64 bytes) | `kleya/cap/metrics/1` |
| `route_key` | `null` (single-instance) or 64-char lowercase hex (`Blake3Digest`) | `null` or `blake3::derive_key(...)` |
| `revision` | 1–64 printable UTF-8 bytes | `0.1.0+abc1234` |
| `ipc_version` | Unsigned integer (`>= 1`) | `1` |

Custom third-party capabilities must use the `kleya/cap/<name>/<version>` ALPN namespace.

### 2. Choose an auth policy and routing mode

| Field | Value | When to use |
|---|---|---|
| `auth_policy` | `"paired-controller-only"` | Remote-admin / execution services (like `kleya-noded`). `kleyad` admits an incoming peer only while it holds the `controller` role on an active, post-quantum-authenticated `kleya/core/1` session for a `paired` `HostBinding` (and never a revoked Node or a Node this host controls). |
| `auth_policy` | `"capability-e2e"` | Peer-to-peer `N:N` services (like `kleya-spaced`). Your daemon may dial arbitrary non-revoked `EndpointId`s via `dial-peer`, performs its own end-to-end authentication bound to `kleyad`'s 32-byte TLS 1.3 `channel_binding` (`EXPORTER-kleya-cap-v1`), and then sends `session-authenticated` so `kleyad` raises the connection's pre-auth receive limits. |
| `route_key` | `null` | At most one daemon instance handles the ALPN on a host (zero extra wire bytes on incoming streams). |
| `route_key` | 64-hex `Blake3Digest` | Multiple daemon instances on the same host share one ALPN (such as multiple mounted Spaces). `kleyad` writes/reads the 32-byte `route_key` prefix inside the encrypted QUIC 1-RTT control stream so instance identity is never exposed in plaintext ALPN. |

### 3. Startup hygiene and socket discovery

At process startup, before initializing async runtimes or binding sockets:

1. **Close inherited file descriptors above stderr (`fd > 2`)** so no stray handles from a parent process leak into your daemon (in Rust, call `kleya_ipc::close_inherited_fds()`).
2. **Resolve `<run_dir>`** in canonical `SUN_PATH_MAX`-safe order (103 bytes on macOS, 107 bytes on Linux):
   1. Explicit `--run-dir` flag or `KLEYA_RUNTIME_DIR` environment variable.
   2. `$XDG_RUNTIME_DIR/kleya` if `$XDG_RUNTIME_DIR` is absolute, non-symlink, owned by your UID, and mode `0700`.
   3. `/run/kleya` (system Node) or `$HOME/.config/kleya/run`.
   4. Automatic fallback to `/tmp/kleya-<uid>` (`0700`) whenever `kleyad.sock` or `kleyad-streams.sock` would exceed `SUN_PATH_MAX`.
3. **Bind your local control socket** at `<run_dir>/caps/<capability>/<instance>.sock` with mode `0600` inside a `0700` directory, verifying `SO_PEERCRED` (Linux) or `LOCAL_PEERCRED` (macOS) matches your effective UID on every accepted connection.
4. **Verify `kleyad.sock` and `kleyad-streams.sock`** before connecting: non-symlink socket, owned by your UID, `mode & 0o077 == 0`, same peer UID.

### 4. Control protocol on `kleyad.sock` (`kleya-ipc` `v1`)

Every message on `kleyad.sock` is a **4-byte big-endian unsigned integer length** followed by a **UTF-8 JSON payload** (`1..=65_536` bytes, `FRAME_MAX = 65_536`).

#### Step A: Send `BusHello`

Immediately after connecting to `kleyad.sock`, send `BusHello`:

```json
{
  "ipc_version": 1,
  "client_kind": "capability",
  "revision": "0.1.0"
}
```

#### Step B: Register the capability

Send a `register-capability` `BusRequest` and wait for `{"kind":"ok"}`:

```json
{
  "kind": "register-capability",
  "descriptor": {
    "capability": "metrics",
    "instance": "default",
    "alpn": "kleya/cap/metrics/1",
    "route_key": null,
    "auth_policy": "paired-controller-only",
    "control_socket": "/run/kleya/caps/metrics/default.sock",
    "revision": "0.1.0",
    "ipc_version": 1
  }
}
```

Keep this registration connection open for the lifetime of your daemon. `kleyad` updates its registration table and the `iroh::Endpoint`'s accepted ALPNs atomically so a dial to a listed capability is never refused for its ALPN, and automatically unregisters your capability on kernel EOF if your process exits or crashes. If `kleyad` restarts and closes the socket, reconnect with jittered backoff (for example 200 ms to 2 s) and re-register.

#### Complete `BusRequest` / `BusResponse` reference

| `BusRequest.kind` | Key fields | Typical `BusResponse` |
|---|---|---|
| `register-capability` | `descriptor: CapabilityDescriptor` | `ok` or `error` |
| `unregister-capability` | `capability`, `instance` | `ok` |
| `list-capabilities` | *(none)* | `capabilities: [CapabilityDescriptor...]` |
| `host-info` | *(none)* | `host-info { endpoint_id, pqc_digest, fingerprint, revision, relay_url, direct_addrs }` |
| `dial-peer` | `peer`, `alpn`, `route_key`, `relay_url`, `direct_addrs` | `session-opened { session_id, peer, channel_binding, verified_peer_pqc }` |
| `close-session` | `session_id` | `ok` |
| `session-authenticated` | `session_id` (`capability-e2e` daemons) | `ok` (raises incoming connection receive limits from 64 KiB / 1 stream to 136 MiB / 100 streams) |
| `open-stream` | `session_id`, `direction: "bi" \| "uni"`, `role: u8 \| null` | `stream-ready { session_id, stream_id, direction, role, claim_token }` |
| `remote-core-request` | `binding`, `frame`, `options` *(CLI only)* | `remote-core-reply { frame, binding }` |
| `revoke-host` | `binding` *(CLI only)* | `ok` (revokes Node locally and closes all sessions with it) |

Error responses use `{"kind":"error","code":"invalid|busy|unauthorized|not-found|stale|io","reason":"..."}`.

### 5. Accepting sessions and claiming QUIC streams on `kleyad-streams.sock`

When a remote peer connects on your registered ALPN (and matching `route_key`, if set), `kleyad` pushes two asynchronous notifications on your registration `kleyad.sock` connection:

```json
{
  "kind": "session-opened",
  "session_id": "s-42",
  "peer": "<64-hex-iroh-endpoint-id>",
  "channel_binding": "<64-hex-tls13-exporter>",
  "verified_peer_pqc": "<64-hex-pqc-digest-or-null>"
}
```

followed by one `stream-ready` frame per accepted (or locally requested via `open-stream`) QUIC stream:

```json
{
  "kind": "stream-ready",
  "session_id": "s-42",
  "stream_id": 0,
  "direction": "bi",
  "role": null,
  "claim_token": "<64-hex-32-byte-random-token>"
}
```

To attach to the bridged QUIC stream without passing raw file descriptors over `SCM_RIGHTS`:

1. Read `StreamReady { claim_token }` from `kleyad.sock` (a single-use 32-byte random token valid for `STREAM_CLAIM_TTL_SECONDS = 10`).
2. Connect to `<run_dir>/kleyad-streams.sock` (verifying `0600` mode and same peer UID; `kleyad` checks `SO_PEERCRED` / `LOCAL_PEERCRED`).
3. Write the **32 raw bytes** decoded from `claim_token`; `kleyad` looks up and consumes the token once so replays fail.
4. Read **1 status byte** — `0x00` confirms the claim (any non-zero byte or EOF means the token expired, was invalid, or was already claimed).
5. Stream raw application bytes 1:1 over the `UnixStream` while `kleyad` relays directly to the remote QUIC stream using 256 KiB copy buffers with backpressure and FIN/RESET propagation.

![Sequence diagram of the five-step QUIC stream claim handshake between a capability daemon, kleyad, and a remote peer: step 1, kleyad sends StreamReady with a single-use 32-byte claim_token on kleyad.sock; step 2, the capability daemon connects to kleyad-streams.sock while kleyad verifies SO_PEERCRED and UID; step 3, the daemon writes the 32 raw token bytes and kleyad looks up and consumes the token within its 10-second TTL; step 4, kleyad replies with a single 0x00 confirmation byte; step 5, raw application bytes flow bidirectionally through kleyad's 256 KiB relay directly to the remote peer's QUIC stream.](assets/capabilities-stream-claim.svg)

If your capability uses `auth_policy = "capability-e2e"`, include the 32-byte `channel_binding` from `session-opened` in your inner handshake transcript so an attacker cannot splice your inner protocol across distinct outer QUIC sessions. Once the peer authenticates (within the 20-second unauthenticated queue window), send `{"kind":"session-authenticated","session_id":"..."}` on `kleyad.sock` so `kleyad` raises the incoming connection from its pre-auth receive cap (64 KiB, 1 bidirectional stream) to the full authenticated limits (136 MiB, 100 bidirectional and 100 unidirectional streams).

### 6. Local and remote control via `CapabilityControl`

Anything your daemon accepts on `<run_dir>/caps/<capability>/<instance>.sock` can also be invoked remotely from an operator's workstation over an authenticated `kleya/core/1` session without exposing a second network listener:

1. The controller CLI sends `CoreFrame::CapabilityControl { capability, instance, payload_b64 }` (capped at `FRAME_MAX = 65_536` bytes) to the remote Node's `kleyad`.
2. Remote `kleyad` looks up the registered capability's `control_socket`, connects with peer-UID verification, writes the raw decoded payload bytes verbatim, reads the reply, and returns `CoreFrame::CapabilityControlReply { payload_b64 }`.
3. `kleyad` never parses or decrypts `payload_b64` — this is how `kleya space attach` performs `ML-KEM-768` subkey delivery directly to a remote `kleya-spaced` while keeping `kleyad` zero-knowledge.

### 7. Packaging, supervision, and testing

- **Installation:** Drop the compiled `kleya-<name>d` binary into `capabilities.bin_dir` (`chmod 755`, owned by you or `root`, not a symlink).
- **Linux systemd unit:** On Linux Nodes, run your capability as an unprivileged systemd unit owned by the development user (`After=kleyad.service`, `Restart=always`, `RestartSec=1`) so it starts cleanly alongside `kleyad` and survives independent restarts.
- **Testing without mocks:** Write integration tests using `crates/kleya-ipc` directly against a real loopback `kleyad` (`bind_endpoint(..., loopback_only: true)`). Verify `0600` socket enforcement, `claim_token` replay rejection, `kleyad` restart reconnection, and frame size boundaries (`FRAME_MAX - 1`, `FRAME_MAX`, `FRAME_MAX + 1`).

---

## Reference: Building Tier 2 stdio plugins

Tier 2 plugins are short-lived executables installed in trusted `capabilities.bin_dir`. They can be written in any language — Rust, Go, Python, or shell — as long as they follow the strict stdio JSON contract and send all diagnostics exclusively to `stderr`.

### 1. Compute provider plugins (`kleya-node-<provider>`)

- **Protocol:** `node-provider/v1`, line-delimited UTF-8 JSON on stdin/stdout (`<= 65_536` bytes per line).
- **Name rule:** `kleya-node-<provider>` where `<provider>` matches `^[a-z][a-z0-9-]{0,31}$`.
- **Methods:** `describe-provider`, `enrollment-preflight`, `launch`, `wait-running`, `list`, `describe`, `find-by-nonce`, `terminate`, `enrollment-seal`, and `cancel` (on `SIGINT`, `kleya` sends `cancel` and waits up to 2 seconds before closing stdin).
- **Full wire contract & error codes:** See [Nodes Guide — Building a custom compute provider plugin](nodes.md#building-a-custom-compute-provider-plugin-node-providerv1) and [`crates/kleya-node-aws/`](../crates/kleya-node-aws/).

### 2. Enrollment attestation helpers (`kleya-enroll-<provider>`)

Used on cloud Nodes during `--enrollment secret` boot so `kleyad` can decrypt a cloud-sealed 32-byte enrollment secret without linking any cloud SDK.

- **Invocation:** Remote `kleyad` spawns `/opt/kleya/bin/kleya-enroll-<provider>` (after `bin_dir` trust checks) with no secrets in argv or environment variables, writes **one** UTF-8 JSON line to stdin, closes stdin, and reads **one** UTF-8 JSON line from stdout within **30 seconds** (`<= 65_536` bytes).
- **Request (`EnrollOpenRequest`):**
  ```json
  {
    "protocol": "enroll-provider/v1",
    "delivery_key": "arn:aws:kms:eu-west-1:123456789012:key/...",
    "host_id": "arn:aws:ec2:eu-west-1:123456789012:instance/i-0123456789abcdef0",
    "nonce": "<64-hex-launch-nonce>",
    "controller": "<64-hex-controller-endpoint-id>",
    "node_endpoint": "<64-hex-node-endpoint-id>",
    "envelope_b64": "<base64-ciphertext>"
  }
  ```
- **Reply (`EnrollOpenResponse`):**
  ```json
  {"kind":"secret","secret_b64":"<44-char-base64-of-32-byte-secret>"}
  ```
  or on failure:
  ```json
  {"kind":"error","reason":"instance identity mismatch"}
  ```
- **Reference implementation:** [`crates/kleya-enroll-aws/`](../crates/kleya-enroll-aws/) verifies the running instance ARN via IMDSv2, calls `kms:Decrypt` with encryption context bound to `purpose=kleya/enroll/1`, `instance`, `nonce`, `controller`, and `node_endpoint`, checks that the returned `key_id` equals `delivery_key`, and zeroizes plaintext buffers before exiting.

### 3. Session credential plugins (`kleya-auth-<preset>`)

- **Invocation:** Two-phase CLI (`kleya-auth-<preset> describe <preset>` before user approval, then `kleya-auth-<preset> issue <preset>` after interactive confirmation on stderr), closed stdin, `<= 128 KiB` JSON stdout, 30-second timeout.
- **Full protocol & allowlists:** See [Credentials Guide — Building custom `kleya-auth-<name>` plugins](credentials.md#building-custom-kleya-auth-name-plugins).

## Related guides

- [Architecture](architecture.md) — system topology, crate isolation, and failure boundaries
- [Networking & Encryption](networking.md) — `iroh` QUIC routing, post-quantum handshakes, and stream bridging internals
- [Nodes Guide](nodes.md) and [Spaces Guide](spaces.md) — operating the built-in Tier 1 capabilities

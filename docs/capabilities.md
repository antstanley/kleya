# Capabilities & Plugins

Kleya is made of parts that you add when you need them. This page has two halves. The first is for everybody: which parts there are, and how to add, update and remove them. The second is a reference for programmers who want to [write a capability](#reference-building-a-custom-tier-1-capability) or [a plugin](#reference-building-tier-2-stdio-plugins).

## Two-tier plugin model

`kleyad`, the core, runs on every machine and makes the connections. Everything else is a program of its own:

- A **capability** (Tier 1) keeps running beside `kleyad`, and offers a feature to other machines.
- A **plugin** (Tier 2) does one task and ends. For example, it starts a machine in AWS.

![Two-tier plugin hierarchy diagram: at the top, kleya CLI connects over AF_UNIX (kleya-ipc) to kleyad Core and spawns two short-lived Tier 2 workstation plugins over stdio — kleya-node compute plugins using stdio JSON-RPC for cloud provisioning and kleya-auth session plugins using two-phase describe and issue commands for credentials. Below kleyad Core (which owns the single iroh QUIC endpoint and kleyad.sock / kleyad-streams.sock), two long-running Tier 1 capability daemons attach over 0600 AF_UNIX v1 — kleya-noded in blue for kleya/node/1 and kleya-spaced in green for kleya/space/1 — alongside the boot-once Tier 2 kleya-enroll helper invoked over stdio JSON-RPC.](assets/capabilities-tiers.svg)

### Built-in capabilities and plugins

| Kind | Program | What it is for | Where it runs |
|---|---|---|---|
| Capability `nodes` | `kleya-noded` | Runs programs, jobs and terminals on a Node, copies files, and installs a [Library](library.md) | On each Node |
| Capability `spaces` | `kleya-spaced` | Opens a [Space](spaces.md) as a folder and stores its files | On each machine that opens a Space |
| Plugin for `aws` Nodes | `kleya-node-aws` | Sets up your AWS account, and starts, lists and ends Nodes there | On your own machine |
| Plugin for pairing in `aws` | `kleya-enroll-aws` | Opens the secret with which a new Node pairs | On a Node, at its first start |
| Plugins for credentials | `kleya-auth-<preset>` | Get [credentials](credentials.md#building-custom-kleya-auth-name-plugins) from a source that Kleya does not know | On your own machine |

A **Library** is not a capability that you have to enable. `kleya` checks it and `kleya-noded` installs it, so it works on every Node.

### Why process isolation matters

- **A failure stays where it is.** If `kleyad` or `kleya-noded` stops or restarts, an open Space stays open, and you can go on working with its files.
- **You can update one part alone.** On a Node, `kleyad` replaces `kleya-noded` and restarts it. If the new one does not register within **15 seconds**, `kleyad` puts the previous one back and starts that. This needs [the right to restart services](nodes.md#letting-kleyad-restart-services), which launched Nodes have. `kleya-spaced` is replaced without a restart: open Spaces go on with the old version, and the next mount uses the new one.
- **Each part has only what it needs.** `kleyad` has no cloud libraries, and only the plugin for a cloud uses your rights to start machines there.

## Managing capabilities and plugins

```bash
# What is installed on this machine, and what runs
kleya cap list
kleya node provider list

# Install a capability or a plugin on this machine
kleya cap enable spaces
kleya node provider enable aws

# Update them. `kleya update` does this too, together with kleya itself
kleya cap update
kleya node provider update

# Stop a capability
kleya cap disable spaces
```

Kleya installs none of these unless you ask for it with `enable`, with `update` or in the installer. `cap update` without a name updates the capabilities under `enabled` in the [configuration](configuration.md), by default only `nodes`. `cap disable spaces` closes the open Spaces of this machine first. It deletes no files.

To remove a plugin or a capability from this machine, delete its program from `bin_dir`. `kleya node provider disable aws` only names the file. It changes nothing, and Nodes in AWS keep running.

**What `enable` does.** If the program is missing or has another version, `enable` downloads the one that fits your `kleya`. It checks the BLAKE3 digest and tries the program before it puts it in place. A program that Kleya does not publish has to be there already, and is only checked.

### On a Node

Add `--node` to work on a paired Node:

```bash
kleya cap list --node dev
kleya cap enable spaces --node dev
kleya cap update --node dev
```

- **`enable`** sends the program from your machine, if it was built for the operating system of the Node. Otherwise, for example from a Mac to a Linux Node, it says so, sends nothing, and enables the program that is already there. The processor type has to match too: a Node refuses a program that it cannot run.
- **`update`** sends the capabilities that are listed under `enabled` in the configuration of **your own machine**. By default that is only `nodes`. To update another one, name it: `kleya cap update spaces --node dev`. If your machine lacks a program that the Node can run, for example because it is a Mac, nothing is sent and the command fails.
- **`disable`** cannot stop a service on a launched Node, because `kleyad` there may only restart services. The command exits `74` and names the command to run on the Node.

### Trusted `bin_dir` security policy

Kleya starts its programs only from one directory, `bin_dir`, and never searches `PATH` for them. It is the directory that `kleya` itself is in, or the one that `capabilities.bin_dir` names. On a launched Node it is `/opt/kleya/bin`. Before Kleya starts a program, it checks:

1. `bin_dir` is an absolute path and no symlink, belongs to you or root, and nobody else can write to it (`mode & 0o022 == 0`).
2. The program has a plain name without `/`, `\`, `..` or NUL. It is a regular file in `bin_dir` and no symlink, belongs to you or root, nobody else can write to it, and it can be executed (`mode & 0o111 != 0`).

---

## Reference: Building a custom Tier 1 capability

A capability is a program named `kleya-<name>d` that talks to `kleyad` through Unix sockets. You can write it in any language that can send JSON over a socket. In Rust, `crates/kleya-ipc` does this for you.

Your program needs no network code. `kleyad` makes the connections, also between machines behind routers, and can check for you that the other side is the paired controller.

Two terms are used below. An **ALPN** is the name of a protocol, which the two sides agree on when they connect. Each capability has one of its own. A **session** is one connection to one other machine for one ALPN.

### 1. Naming and validation rules

Every identifier sent on `kleyad.sock` must satisfy the workspace schema in [`.specs/canonical-types.schema.json`](../.specs/canonical-types.schema.json):

| Field | Pattern / bounds | Example |
|---|---|---|
| `capability` (`CapabilityName`) | `^[a-z][a-z0-9-]{0,31}$` (1–32 bytes) | `metrics`, `port-fwd` |
| Binary filename | `kleya-<capability>d` inside trusted `bin_dir` | `kleya-metricsd` |
| `instance` | `^[a-z0-9][a-z0-9_-]{0,62}$` (1–63 bytes) | `default`, `prod-eu` |
| `alpn` (`AlpnName`) | `^kleya/(core\|node\|space\|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$` (1–64 bytes) | `kleya/cap/metrics/1` |
| `route_key` | `null` (single-instance) or 64-char lowercase hex (`Blake3Digest`) | `null` or `blake3::derive_key(...)` |
| `revision` | 1–64 printable ASCII characters, without spaces | `0.1.0+abc1234` |
| `ipc_version` | Unsigned integer (`>= 1`) | `1` |

A capability of your own must use an ALPN of the form `kleya/cap/<name>/<version>`.

### 2. Choose an auth policy and routing mode

| Field | Value | When to use |
|---|---|---|
| `auth_policy` | `"paired-controller-only"` | For services that control a machine, like `kleya-noded`. `kleyad` lets in only the paired controller of this machine, and only while its `kleya/core/1` session is open. It never lets in a revoked Node or a Node that this machine controls. |
| `auth_policy` | `"capability-e2e"` | For services between many equal machines, like `kleya-spaced`. Your program can connect to any `EndpointId` that is not revoked, with `dial-peer`. It has to authenticate the other side itself, and bind that to the 32-byte `channel_binding` of the connection (TLS 1.3 exporter `EXPORTER-kleya-cap-v1`). Then it sends `session-authenticated`, and `kleyad` raises the receive limits of the connection. |
| `route_key` | `null` | One instance of your program handles the ALPN on a machine. |
| `route_key` | 64-hex `Blake3Digest` | Several instances share one ALPN, as several open Spaces do. The first 32 bytes of the encrypted control stream name the instance, so that nobody on the network can see it. |

### 3. Startup hygiene and socket discovery

When your program starts, before it creates an async runtime or a socket:

1. **Close inherited file descriptors above stderr (`fd > 2`)** so that no open file of the parent process stays open in it (in Rust, call `kleya_ipc::close_inherited_fds()`).
2. **Find `<run_dir>`**, in this order:
   1. The directory in `--run-dir`. All daemons of Kleya take this option. `KLEYA_RUNTIME_DIR` does the same for `kleya`, but `kleyad` does not read it.
   2. `$XDG_RUNTIME_DIR/kleya` if `$XDG_RUNTIME_DIR` is absolute, non-symlink, owned by your UID, and mode `0700`.
   3. `/run/kleya` (system Node) or `$HOME/.config/kleya/run`.
   4. `/tmp/kleya-<uid>` (`0700`) instead, if the path of `kleyad.sock` or `kleyad-streams.sock` would be longer than 103 bytes on macOS or 107 on Linux.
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

Keep this connection open as long as your program runs. When it closes, also after a crash, `kleyad` removes the registration. If `kleyad` restarts, it closes the connection. Then connect and register again, after a random wait of for example 200 ms to 2 s. As soon as a capability is in the list of `list-capabilities`, other machines can connect to it.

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
| `remote-core-request` | `binding`, `frame`, `options` *(CLI only)* | `remote-core-reply { frame, binding, node_revision }` |
| `revoke-host` | `binding` *(CLI only)* | `host-revoked { binding, closed_sessions }` (this machine no longer trusts the Node, and all sessions with it are closed) |

Error responses use `{"kind":"error","code":"...","reason":"..."}`. The code is `invalid`, `busy`, `unauthorized`, `not-found`, `stale`, `io`, `revision-mismatch` or `no-answer`.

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

To get the data of a stream:

1. Read `StreamReady { claim_token }` from `kleyad.sock` (32 random bytes, which work once and for 10 seconds).
2. Connect to `<run_dir>/kleyad-streams.sock` (verifying `0600` mode and same peer UID; `kleyad` checks `SO_PEERCRED` / `LOCAL_PEERCRED`).
3. Write the **32 raw bytes** decoded from `claim_token`; `kleyad` accepts each token only once.
4. Read **1 status byte** — `0x00` confirms the claim (any non-zero byte or EOF means the token expired, was invalid, or was already claimed).
5. From then on, everything you write goes to the other side, and everything it sends arrives here. `kleyad` copies it in pieces of up to 256 KiB, slows down a sender that is too fast, and passes on the end of a stream or its reset.

![Sequence diagram of the five-step QUIC stream claim handshake between a capability daemon, kleyad, and a remote peer: step 1, kleyad sends StreamReady with a single-use 32-byte claim_token on kleyad.sock; step 2, the capability daemon connects to kleyad-streams.sock while kleyad verifies SO_PEERCRED and UID; step 3, the daemon writes the 32 raw token bytes and kleyad looks up and consumes the token within its 10-second TTL; step 4, kleyad replies with a single 0x00 confirmation byte; step 5, raw application bytes flow bidirectionally through kleyad's 256 KiB relay directly to the remote peer's QUIC stream.](assets/capabilities-stream-claim.svg)

If your capability uses `auth_policy = "capability-e2e"`, make the 32-byte `channel_binding` from `session-opened` part of what your own handshake signs. Otherwise an attacker can pass your handshake on from one connection to another. The other side has 20 seconds to authenticate. Then send `{"kind":"session-authenticated","session_id":"..."}` on `kleyad.sock` so that `kleyad` raises the limits of an incoming connection from 64 KiB and 1 bidirectional stream to 136 MiB, 100 bidirectional and 100 unidirectional streams.

### 6. Local and remote control via `CapabilityControl`

The paired controller can send requests to `<run_dir>/caps/<capability>/<instance>.sock` from its own machine. Your program does nothing extra for this:

1. On the controller, `kleya` sends `CoreFrame::CapabilityControl { capability, instance, payload_b64 }` (capped at `FRAME_MAX = 65_536` bytes) to the remote Node's `kleyad`.
2. Remote `kleyad` looks up the registered capability's `control_socket`, connects with peer-UID verification, writes the raw decoded payload bytes verbatim, reads the reply, and returns `CoreFrame::CapabilityControlReply { payload_b64 }`.
3. `kleyad` never reads `payload_b64`. In this way `kleya space attach` sends encrypted keys to `kleya-spaced` on a Node, and `kleyad` never sees them.

### 7. Packaging, supervision, and testing

- **Installation:** Drop the compiled `kleya-<name>d` binary into `capabilities.bin_dir` (`chmod 755`, owned by you or `root`, not a symlink).
- **Linux systemd unit:** On Linux Nodes, run your capability as an unprivileged systemd unit owned by the development user (`After=kleyad.service`, `Restart=always`, `RestartSec=1`), so that it starts after `kleyad` and comes back after a failure.
- **Testing without mocks:** Write integration tests using `crates/kleya-ipc` directly against a real loopback `kleyad` (`bind_endpoint(..., loopback_only: true)`). Verify `0600` socket enforcement, `claim_token` replay rejection, `kleyad` restart reconnection, and frame size boundaries (`FRAME_MAX - 1`, `FRAME_MAX`, `FRAME_MAX + 1`).

---

## Reference: Building Tier 2 stdio plugins

A plugin is a program in [`bin_dir`](#trusted-bin_dir-security-policy) that does one task and ends. You can write it in any language. It reads its input from arguments or standard input, writes only JSON to standard output, and writes messages for people to standard error.

### 1. Compute provider plugins (`kleya-node-<provider>`)

- **Protocol:** `node-provider/v1`, line-delimited UTF-8 JSON on stdin/stdout (`<= 65_536` bytes per line).
- **Name rule:** `kleya-node-<provider>` where `<provider>` matches `^[a-z][a-z0-9-]{0,31}$`.
- **Environment:** a plugin has the variables of your shell, except for `enrollment-seal`. `kleyad` asks for that one, and has only [some of them](configuration.md#what-the-daemons-get).
- **Methods:** `describe-provider`, `setup-plan`, `setup-step`, `enrollment-preflight`, `launch`, `wait-running`, `list`, `describe`, `find-by-nonce`, `terminate`, `enrollment-seal`, and `cancel` (on `SIGINT`, `kleya` sends `cancel` and waits up to 2 seconds before closing stdin).
- **Full wire contract & error codes:** See [Nodes Guide — Building a custom compute provider plugin](nodes.md#building-a-custom-compute-provider-plugin-node-providerv1) and [`crates/kleya-node-aws/`](../crates/kleya-node-aws/).

### 2. Enrollment attestation helpers (`kleya-enroll-<provider>`)

A Node that was launched with `--enrollment secret` gets a secret of 32 bytes that its cloud has encrypted. `kleyad` has no cloud libraries, so it lets this plugin open the secret.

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
- **Reference implementation:** [`crates/kleya-enroll-aws/`](../crates/kleya-enroll-aws/) verifies the running instance ARN via IMDSv2, calls `kms:Decrypt` with encryption context bound to `purpose=kleya/enroll/1`, `instance`, `nonce`, `controller`, and `service` (the endpoint ID of the Node), checks that the returned `key_id` equals `delivery_key`, and zeroizes plaintext buffers before exiting.

### 3. Session credential plugins (`kleya-auth-<preset>`)

- **Invocation:** Two-phase CLI (`kleya-auth-<preset> describe <preset>` before user approval, then `kleya-auth-<preset> issue <preset>` after interactive confirmation on stderr), closed stdin, `<= 128 KiB` JSON stdout, 30-second timeout.
- **Full protocol & allowlists:** See [Credentials Guide — Building custom `kleya-auth-<name>` plugins](credentials.md#building-custom-kleya-auth-name-plugins).

## Related guides

- [Architecture](architecture.md): which programs there are, and how they are kept apart
- [Networking & Encryption](networking.md): connections, handshakes and streams in detail
- [Nodes Guide](nodes.md) and [Spaces Guide](spaces.md): using the capabilities that Kleya has

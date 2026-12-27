# Architecture

Kleya is built around strict process and dependency isolation. Instead of shipping a monolithic binary that pulls in every cloud SDK, filesystem driver, and network stack, Kleya separates responsibilities into **Core**, **Tier 1 capabilities**, and **Tier 2 plugins**.

## System topology

Your workstation runs the foreground `kleya` CLI, the headless `kleyad` Core daemon, optional `kleya-spaced` mounts, and short-lived Tier 2 plugins (`kleya-node-aws` for cloud provisioning and `kleya-auth-*` for session credentials). Across the network, `kleyad` opens three isolated outbound `iroh` QUIC tunnels — `kleya/core/1` for post-quantum pairing and control, `kleya/node/1` for remote execution on `kleya-noded`, and `kleya/space/1` for peer-to-peer Spaces sync — to a remote Node running its own `kleyad`, `kleya-noded`, optional `kleya-spaced`, and boot-once `kleya-enroll-aws`, while Spaces persist encrypted packlets and leases to S3-compatible object storage.

![System architecture diagram showing an operator workstation on the left and a remote Node on the right. On the workstation, the kleya CLI invokes short-lived Tier 2 plugins kleya-auth-* and kleya-node-aws over stdio and talks over AF_UNIX IPC to kleyad Core and optional kleya-spaced with an owner-only loopback NFSv3 mount. In the middle, kleya-node-aws calls Cloud APIs to provision EC2 and seal secrets while three outbound iroh QUIC tunnels connect the workstation and remote kleyad daemons: kleya/core/1 for pairing and control, kleya/node/1 for execution, and kleya/space/1 for end-to-end encrypted Spaces sync. On the remote Node, kleyad uses boot-once kleya-enroll-aws to decrypt enrollment secrets, routes execution to kleya-noded in blue, and bridges kleya-spaced in green to a local loopback NFSv3 mount and shared encrypted S3 storage.](assets/architecture.svg)

## Core (`kleyad`)

`kleyad` is the headless networking and capability-bus daemon that runs on both workstations and remote Nodes:

- **Zero cloud SDKs:** `kleyad` imports no AWS, GCP, Azure, S3, or NFS libraries.
- **Single `iroh` Endpoint:** `kleya-net` is the sole crate in the workspace that links `iroh`. Every capability shares one UDP socket, NAT traversal path, and relay connection per host.
- **Durable host identity:** Stored under `~/.config/kleya/daemon/` on workstations or `/var/lib/kleya/` on `--system-node` hosts (`identity`, `pqc_identity`, `lock`, and `binding.json` on Nodes).
- **ALPN & `route_key` multiplexing:** Routes incoming QUIC connections by ALPN (`kleya/core/1` handled internally; `kleya/node/1` routed to `kleya-noded`; `kleya/space/1` multiplexed per-Space using an opaque `route_key`).
- **Held-dial fairness & DoS defense:** Protects inbound dialing with source fairness and QUIC Retry validation. Until a peer is authenticated, it can send at most 64 KiB ahead, open one stream and occupy one place in a bounded queue, which it loses after 6 seconds (20 seconds for a Space peer). A source whose dials keep failing is ignored for up to a minute.
- **Workstation auto-start & idle exit:** `kleya` auto-starts `kleyad` from trusted `bin_dir` on demand. On workstations (without `--system-node`), `kleyad` exits automatically after 15 minutes with no active sessions or registered capabilities. On a Node, `kleya` never starts or stops `kleyad`, which belongs to systemd: if it does not answer in `/run/kleya`, `kleya` waits up to 10 seconds for it to come back.
- **FD hygiene:** Before building its Tokio runtime, `kleyad` closes every inherited file descriptor above stderr (`fd > 2`) so no stray handles leak into daemon sockets.

## Tier 1 capabilities (`AF_UNIX` capability bus)

Long-running local services communicate with `kleyad` and `kleya` over owner-only (`0600`) Unix domain sockets inside a `0700` runtime directory (`kleya-ipc` `v1`):

| Socket | Purpose |
|---|---|
| `<run_dir>/kleyad.sock` | Framed JSON control RPC (`BusHello`, `BusRequest`, `BusResponse`): host info, capability registration, peer dialing, stream opening, and `kleya/core/1` control frames. |
| `<run_dir>/kleyad-streams.sock` | Safe-Rust raw byte-stream bridge. When a QUIC stream opens, `kleyad` issues a short-lived one-time `StreamClaimToken` (10-second TTL) over `kleyad.sock`; the client or capability daemon claims the stream on `kleyad-streams.sock` to stream bulk bytes directly (PTYs, pipes, file copy, Space chunks). |
| `<run_dir>/caps/<capability>/<instance>.sock` | Per-capability local control socket (for example `caps/spaces/<space>.sock`). Also reachable remotely via `CoreFrame::CapabilityControl` over `kleya/core/1`. |

Every connection is verified with peer credentials (`SO_PEERCRED` / `LOCAL_PEERCRED`) to match the effective UID.

### Runtime directory resolution (`SUN_LEN` safe)

Unix socket paths are capped at 103 bytes on macOS and 107 bytes on Linux (`SUN_PATH_MAX`). `kleya-ipc` resolves `<run_dir>` in this order:

1. Explicit `KLEYA_RUNTIME_DIR` (CLI) or `--run-dir` (daemons).
2. `$XDG_RUNTIME_DIR/kleya` if `$XDG_RUNTIME_DIR` is absolute, non-symlink, owned by you, and mode `0700`.
3. `/run/kleya` (when `--system-node` is set) or `$HOME/.config/kleya/run`.
4. **Automatic fallback to `/tmp/kleya-<uid>`** whenever `kleyad.sock` or `kleyad-streams.sock` in the primary candidate would exceed `SUN_PATH_MAX`.

### Failure-domain isolation

Each Tier 1 capability runs in its own OS process (and its own systemd unit on Linux Nodes: `kleyad.service`, `kleya-noded.service`, `kleya-spaced@.service`):

- Restarting or updating `kleyad` or `kleya-noded` leaves active `kleya-spaced` loopback NFSv3 mounts running and serving local reads/writes.
- Capability daemons re-register with `kleyad` automatically with backoff when `kleyad` restarts.
- On launched Nodes, `kleyad.service` may use at most half of the host's memory. Beyond that the kernel ends it and systemd starts it again, so the Node stays up. The programs that `kleya-noded` starts share 85 % of the memory, and each session has [a limit of its own](nodes.md#memory).
- `kleya update` downloads, verifies and tries every new binary before it replaces any, and replaces `kleya` last. The binaries on a workstation speak one protocol revision, so it refuses a release that lacks one of them.
- `kleya update` marks `kleya-spaced` as `stage-only` while Spaces are mounted so active filesystems are never abruptly unmounted.

## Tier 2 plugins (stdio JSON-RPC)

Short-lived operations that need cloud SDKs, workload attestation, or external auth tools run as isolated subprocesses discovered in trusted `bin_dir`:

| Plugin pattern | Protocol | Invoked by | Role |
|---|---|---|---|
| `kleya-node-<provider>` | `node-provider/v1` (line-delimited JSON-RPC on stdin/stdout; diagnostics on stderr) | `kleya` CLI | Cloud compute provisioning (`describe-provider`, `enrollment-preflight`, `launch`, `wait-running`, `list`, `describe`, `find-by-nonce`, `terminate`, `enrollment-seal`, `cancel`). Ships `kleya-node-aws`. |
| `kleya-enroll-<provider>` | `enroll-provider/v1` (one-shot single-line JSON on stdin/stdout, 64 KiB cap, 30s timeout) | Remote `kleyad` | Workload-side secret decryption on first boot (`--enrollment secret`). Ships `kleya-enroll-aws` (links only IMDSv2 + KMS `Decrypt`). |
| `kleya-auth-<name>` | Two-phase CLI (`describe <preset>` and `issue <preset>`, 128 KiB cap, 30s timeout) | `kleya` CLI | Custom operator session credential providers alongside built-in `kleya-auth-aws` and external tool/keychain adapters. |

### Trusted `bin_dir` policy

Before executing `kleyad`, a capability daemon, or any Tier 2 plugin, Kleya verifies:
1. `bin_dir` is an absolute, non-symlink directory owned by the effective UID or `root`, with no group or world write bits (`mode & 0o022 == 0`).
2. The target binary is a plain filename (no `/`, `\`, `..`, or NUL), is a non-symlink regular file inside `bin_dir`, is owned by the effective UID or `root`, has no group or world write bits, and has at least one execute bit (`mode & 0o111 != 0`).

## Post-quantum cryptography & security model

Kleya uses defense-in-depth post-quantum hybrids paired with classical primitives across identity, key exchange, storage, and release verification:

| Surface | Primitives | Details |
|---|---|---|
| **Host identity (`kleyad`)** | `Ed25519` + `ML-DSA-65` (FIPS 204), `BLAKE3` | Each host holds an `Ed25519` transport key (`iroh::EndpointId`) and an `ML-DSA-65` identity key. The out-of-band host fingerprint is a 64-hex composite `BLAKE3` digest (`kleya 2026-12-21 host fingerprint v3`) over both public keys. |
| **Node enrollment (`kleya/core/1`)** | `ML-KEM-768` (FIPS 203) + `ML-DSA-65` + `BLAKE3-XOF` | Pairing derives a shared pairing key via `ML-KEM-768` bound to both endpoints, the QUIC connection that carries the handshake, the launch nonce, and either a KMS-sealed 32-byte secret (`--enrollment secret`) or the operator-verified composite BLAKE3 fingerprint (`--enrollment fingerprint`). |
| **Spaces root & member keys** | `ML-DSA-65` + `Ed25519` (`mldsa65-ed25519`) | Root `KeyEnvelope` stores 32-byte FIPS 204 `ML-DSA-65` and `Ed25519` seeds plus a 32-byte Space Master AEAD key (`< 400` bytes JSON). All manifests, grants, leases, and commit certificates carry dual signatures — both halves must verify. |
| **Spaces subkey delivery** | `ML-KEM-768` + `ChaCha20-Poly1305` | `kleya` never sends root keys to `kleya-spaced`. It mints a time-bounded `SpaceGrant` and wraps derived domain subkeys (`AttachSubkeys`) to the daemon's ephemeral `ML-KEM-768` encapsulation key, then zeroizes root keys before returning. |
| **Spaces storage & wire framing** | `ChaCha20-Poly1305` + `BLAKE3` | Every S3 control object (`SealedEnvelope`), `.spack` chunk packlet, local disk cache extent, and `kleya/space/1` control frame is AEAD-encrypted with unique salts/nonces and authenticated with `BLAKE3`. |
| **Dedicated session grants** | `ML-DSA-65` + `Ed25519` (`kleya-session-v2`) | Keychain / 1Password / Azure Key Vault / Windows Credential Manager session items require a detached 3,373-byte hybrid signature verified against a pinned 1,984-byte issuer public key in `~/.config/kleya/session/<preset>.pub`. |
| **Release & binary updates** | TLS 1.3 (`X25519MLKEM768` preferred) + `BLAKE3` | `kleya update`, `kleya cap enable`, and `kleya node provider enable` require TLS 1.3 with `X25519MLKEM768` prioritized first and reject any release without a `blake3.sum` digest match (zero SHA-256 fallback). |

### Credential isolation

- **Provisioning credentials** stay strictly inside `kleya-node-<provider>` (for example `kleya-node-aws`).
- **Operator session grants** are unlocked and interactively approved exclusively in the foreground `kleya` CLI (`kleya space creds sync`, or `--preset` of a command that starts a program), or for stored secrets [approved there in advance](credentials.md#approving-secrets-in-advance), never consulting provisioning profiles, and delivered in memory to `kleya-spaced`, or to `kleya-noded` for the programs of that one command.
- **Workstation & Node daemons** (`kleyad`, `kleya-noded`, `kleya-spaced`) never unlock operator keychains directly.
- **Zero SSH:** Cloud Node bootstrap masks all SSH units (`ssh.service`, `sshd.service`, and sockets), verifies port 22 has no listener via `/usr/local/libexec/kleya-check-ssh`, and attaches a zero-ingress `kleya-service` security group.

## Deep dives

- [Capabilities & Plugins](capabilities.md) — how Tier 1 daemons and Tier 2 stdio plugins register on `kleyad.sock`, claim QUIC streams on `kleyad-streams.sock`, and how to build your own capability or plugin.
- [Networking & Encryption](networking.md) — deep dive into `iroh` 1.7 QUIC transport, NAT traversal, DoS fairness, post-quantum `kleya/core/1` and `kleya/space/1` handshakes, and at-rest encryption.

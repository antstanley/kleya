# Networking & Encryption

Kleya replaces SSH, bastion hosts, inbound firewall rules, and overlay VPNs with outbound-only `iroh` QUIC tunnels layered with post-quantum cryptography across every trust boundary — host identity, pairing, peer-to-peer Spaces traffic, S3 object storage, local disk caches, session grants, and binary updates. Even if an observer records every packet on the wire or lists every object in your S3 bucket today, no classical or future quantum attacker can recover plaintext code, credentials, or topology.

## 1. Transport layer (`iroh` 1.7 QUIC)

Every workstation and remote Node runs a single `kleyad` process backed by `crates/kleya-net` — the **only** crate in the entire workspace that depends on `iroh`. All capabilities (`kleya-noded`, `kleya-spaced`, and custom `kleya-<cap>d` daemons) attach locally through `kleyad.sock` and `kleyad-streams.sock` and share that single UDP socket and NAT mapping, while `kleyad` maintains three separate QUIC connections (`kleya/core/1`, `kleya/node/1`, and `kleya/space/1`) over direct UDP hole-punching or an encrypted `iroh` relay so bulk Space transfers never starve interactive Node PTYs or Core heartbeats.

![Transport layer diagram showing a workstation kleyad on the left and a remote Node kleyad on the right, each binding a single iroh 1.7 Endpoint on one UDP socket backed by local kleyad.sock and kleyad-streams.sock Unix sockets. Between the two endpoints, three separate bidirectional QUIC connections carry traffic over direct UDP hole-punching or an encrypted iroh relay with an independent 136 MiB receive window per ALPN: kleya/core/1 in orange for pairing and control, kleya/node/1 in blue for interactive PTYs and exec, and kleya/space/1 in green for bulk Space chunk sync.](assets/networking-transport.svg)

### NAT traversal, relays, and zero-SSH posture

- **Outbound-only connectivity:** `kleyad` binds one `iroh` 1.7 `Endpoint` using `presets::N0` (relay-only discovery). Hosts behind residential NAT, CGNAT, corporate firewalls, or zero-ingress cloud VPCs establish outbound connections automatically — upgrading to direct UDP hole-punched paths whenever peers can reach each other directly, and falling back transparently to encrypted `iroh` relays otherwise.
- **Zero-knowledge relays:** Relays forward only opaque QUIC ciphertext (TLS 1.3) plus Kleya's inner post-quantum envelopes. Relays never possess host keys, pairing keys, or Space subkeys.
- **Direct hints to skip discovery latency:** When dialing peers in a Space (`BusRequest::DialPeer`), `kleya-spaced` passes the peer's encrypted-in-S3 `relay_url` and `direct_addrs` hints into `iroh::EndpointAddr` so connections avoid pkarr lookup delays.
- **Zero inbound attack surface on cloud Nodes:** `kleya-node-aws` attaches an egress-only `kleya-service` security group (zero inbound rules, unrestricted outbound IPv4), masks `ssh.service`, `sshd.service`, and their sockets at first boot, verifies TCP port 22 has zero listeners via `/usr/local/libexec/kleya-check-ssh`, and never creates EC2 SSH key pairs.

### Per-ALPN isolation and QUIC flow-control tuning

Rather than multiplexing unrelated workloads inside a single QUIC connection, `kleya-net` maintains a **separate QUIC connection per `(peer, alpn)` pair** over the host's single UDP binding. Bulk `kleya/space/1` packlet transfers therefore cannot exhaust connection flow-control windows needed by interactive `kleya/node/1` PTYs or `kleya/core/1` heartbeats.

| Parameter | Value | Purpose |
|---|---|---|
| `STREAM_RECEIVE_WINDOW` | `64 MiB` (`67_108_864` B) | Sustains high-BDP single-stream throughput (file copy, `.spack` chunk hydration). |
| `CONNECTION_RECEIVE_WINDOW` | `136 MiB` (`142_606_336` B) | `2 × 64 MiB + 8 MiB` headroom so concurrent control + data streams do not stall. |
| `SEND_WINDOW` | `128 MiB` (`134_217_728` B) | Bounds in-flight unacknowledged data per QUIC connection. |
| `CLOSE_DRAIN_TIMEOUT` | `3 s` | Maximum drain time on endpoint shutdown or stale session teardown. |
| Heartbeat / silence | `10 s` / `30 s` | Detects half-open paths cleanly across network transitions. |
| Parked controller sessions | Up to `16` (`3 s` `Park`/`Parked` probe) | Reuses authenticated sessions across rapid CLI calls; idle workstation `kleyad` exits after 15 minutes when no capability is registered. |

Commands to different Nodes run side by side: a Node that is switched off holds up only the commands to itself. `kleyad` opens sessions with at most **32** Nodes at the same time, and further commands wait until one of these answers or its time is over. Commands to the same Node, and enrollments, follow one another.

### Inbound DoS defense, pre-auth limits, and held-dial fairness

Because `kleyad` accepts unsolicited QUIC dials over the internet before authentication completes, `kleya-net` bounds what any unauthenticated peer or source can make `kleyad` hold:

- **Pre-authentication receive caps:** Every incoming connection starts restricted to a **64 KiB** connection receive window, **1 bidirectional** stream, and **0 unidirectional** streams (QUIC datagrams disabled). `kleyad` raises a connection to the full authenticated limits (`136 MiB` receive window, `100` bidirectional + `100` unidirectional streams) only once the peer authenticates — after `kleya/core/1` completes, on controller admission for `paired-controller-only`, or when a `capability-e2e` daemon sends `SessionAuthenticated`.
- **Bounded, source-fair queues:** Each unauthenticated incoming connection occupies one slot in a bounded queue — **256** QUIC handshakes in progress (`6 s`), **256** held `kleya/core/1` connections (`6 s`), or **64** `capability-e2e` connections awaiting `SessionAuthenticated` (`20 s`, with the opening stream and `route_key` required within `5 s`). Sources are classified by relay-vouched `EndpointId`, direct IPv4 address **after QUIC Retry validation**, or direct IPv6 `/48` prefix **after QUIC Retry validation**. When full, `kleyad` evicts the oldest entry from the source holding the most slots so a single flooder cannot starve legitimate peers.
- **Failed-dial throttling & greeting pacing:** After **1,024** unauthenticated or failed incoming dials from one source within 60 seconds, `kleyad` ignores further dials from that source until the 60-second window expires. Simultaneous pre-auth greetings are capped at **64** (`10 s` `HELLO_TIMEOUT`, 256 burst then 1 per 16 ms), prioritizing paired relayed dials. Unregistered ALPNs are rejected during the QUIC handshake before any stream opens, and on launched Linux Nodes `kleyad.service` sets `MemoryMax=50%` as a kernel safety floor.

---

## 2. Cryptographic primitives & hybrid post-quantum design

Kleya layers **NIST-standardized post-quantum primitives** (`ML-DSA-65` and `ML-KEM-768` via `aws-lc-rs`) with classical primitives (`Ed25519`, `X25519`, `ChaCha20-Poly1305`) and **`BLAKE3`** everywhere for hashing, keyed MACs, domain-separated KDFs, and XOF key expansion. Core and Spaces protocols eliminate `SHA-256`, `HMAC-SHA256`, and `HKDF-SHA256` completely.

| Primitive | Standard / library | Sizes | Used for |
|---|---|---|---|
| **Ed25519** | RFC 8032 (`iroh` / `aws-lc-rs`) | 32 B seed/pub, 64 B sig | `iroh::EndpointId` transport identity; classical half of all hybrid signatures. |
| **ML-DSA-65** | FIPS 204 (`aws-lc-rs`) | 32 B seed, 1,952 B pub, 3,309 B sig | Post-quantum host identity, Space root & member signatures, commit attestations, `kleya-session-v2` issuer attestations. |
| **ML-KEM-768** | FIPS 203 (`aws-lc-rs`) | 1,184 B encaps key, 1,088 B ciphertext, 32 B shared secret | Ephemeral PQ key exchange on `kleya/core/1`, `kleya/space/1`, and `SpaceGrant` subkey wrapping. |
| **ChaCha20-Poly1305** | RFC 8439 (`aws-lc-rs`) | 32 B key, 12 B nonce, 16 B tag | AEAD encryption of `kleya/space/1` control & data streams, S3 objects (`.sealed`, `.snap`, `.spack`), and local NVMe cache/database extents. |
| **BLAKE3** | `blake3` (hash, `keyed_hash`, `derive_key`, XOF) | 32 B digests/keys, arbitrary XOF | Composite fingerprints, handshake key schedules, Space domain KDFs, S3 key anonymization, file & release integrity. |
| **TLS 1.3 `X25519MLKEM768`** | RFC 8446 + hybrid PQ group (`aws-lc-rs`) | Ephemeral per HTTPS connection | Release downloads and binary updates (`kleya update`, `kleya cap enable`, `kleya node provider enable`). |

All secret key material is wrapped in `Zeroizing` memory and wiped on drop.

---

## 3. Durable host identity & composite fingerprint

Every machine running `kleyad` persists two durable private seeds in its state directory (`~/.config/kleya/daemon/` on workstations, `/var/lib/kleya/` on `--system-node` hosts):

- `identity` — 32-byte `Ed25519` seed defining the host's 64-hex `iroh::EndpointId`.
- `pqc_identity` — 32-byte FIPS 204 `ML-DSA-65` seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)` into its 1,952-byte public key.

`kleyad` enforces mode `0600`, single hard link, non-symlink path, and matching owner UID on every load, and **refuses silent key rotation** once keys exist.

### Composite host fingerprint

For out-of-band human verification (`kleya daemon fingerprint` / `kleyad fingerprint --system-node`), Kleya binds **both** public keys into a single 64-character lowercase hex digest:

```text
fingerprint = BLAKE3::derive_key(
  context = "kleya 2026-12-21 host fingerprint v3",
  input   = u32_be(32)   || ed25519_pub_32b
         || u32_be(1952) || mldsa65_pub_1952b
)
```

Verifying this single 64-hex string during `--enrollment fingerprint` pins both the host's `Ed25519` transport key and its `ML-DSA-65` post-quantum identity simultaneously.

---

## 4. Post-quantum enrollment & reconnect (`kleya/core/1`)

Before `kleyad` will route any `paired-controller-only` capability (such as `kleya/node/1`) or execute remote Core commands, controller and Node complete a six-step mutually authenticated post-quantum handshake over `kleya/core/1`. The controller dials the Node, receives `Hello`, generates an ephemeral `ML-KEM-768` keypair and 32-byte challenge (plus a KMS-sealed secret envelope in `secret` mode), verifies the Node's `ML-DSA-65`-signed and `BLAKE3-XOF`-authenticated `Proof` before persisting `HostBinding`, and finishes with a keyed `Commit` that the Node validates and acknowledges with `Paired`.

![Six-step sequence diagram of the post-quantum enrollment handshake on kleya/core/1 between Controller kleyad and Node kleyad: step 1, controller dials QUIC ALPN kleya/core/1; step 2, Node sends revision and Hello with host_id, nonce, and boot; controller generates an ephemeral ML-KEM-768 keypair and 32-byte challenge (sealing a 32-byte secret via its kleya-node provider plugin in secret mode); step 3, controller sends Challenge; Node decrypts the secret via its kleya-enroll helper if in secret mode, encapsulates ML-KEM-768, signs the 4,403-byte transcript with ML-DSA-65, and derives pairing_key, node_proof_key, and ack_key via BLAKE3-XOF; step 4, Node returns Proof; controller verifies signature, fingerprint or secret, and tag, then atomically persists HostBinding; step 5, controller sends Commit with keyed_hash(ack_key, transcript); step 6, Node verifies the tag, persists HostBinding, and confirms Paired.](assets/networking-enrollment.svg)

### Canonical 4,403-byte transcript

Both sides construct an exact **4,403-byte** length-prefixed transcript (each of the 8 fields preceded by a 4-byte big-endian byte length):

```text
transcript = len_prefixed(
  "kleya/core-enroll/1",   // 19 B domain prefix
  nonce,                   // 32 B launch correlation nonce
  controller_id,           // 32 B controller Ed25519 EndpointId
  node_id,                 // 32 B Node Ed25519 EndpointId
  challenge,               // 32 B fresh controller challenge
  kem_pub,                 // 1,184 B fresh ML-KEM-768 encapsulation key
  kem_ct,                  // 1,088 B fresh ML-KEM-768 ciphertext
  mldsa65_pub              // 1,952 B Node durable ML-DSA-65 public key
)
```

The Node signs `transcript` with its durable `ML-DSA-65` key (`3,309`-byte signature), and both sides derive `(pairing_key, node_proof_key, controller_ack_key)` via `BLAKE3-XOF` using the context matching the handshake mode:

| Mode | `BLAKE3-XOF` context string | Key material input | When used |
|---|---|---|---|
| **Automatic secret** (`--enrollment secret`) | `"kleya 2026-12-21 core-secret xof v1"` | `0x01 \|\| secret_32b \|\| mlkem768_ss \|\| blake3(transcript)` | First-boot cloud VM pairing. Controller seals `secret_32b` via `kleya-node-aws` (`kms:Encrypt` bound to `purpose=kleya/enroll/1`, `instance`, `nonce`, `controller`, `node_endpoint`); Node opens it once via `kleya-enroll-aws` (IMDSv2 + `kms:Decrypt`). |
| **Manual fingerprint** (`--enrollment fingerprint`) | `"kleya 2026-12-21 core-manual xof v1"` | `0x00 \|\| mlkem768_ss \|\| blake3(transcript)` | Bare-metal, macOS, container, or zero-IAM cloud pairing. Controller checks all 64 hex digits of the operator-supplied composite BLAKE3 fingerprint in constant time. |
| **Paired reconnect** | `"kleya 2026-12-21 core-rekey xof v1"` | `0x01 \|\| pairing_key \|\| mlkem768_ss \|\| blake3(transcript)` | Every subsequent connection after pairing. Generates fresh ephemeral `ML-KEM-768` forward secrecy and verifies `node_pqc`, fresh `ML-DSA-65` signature, and mutual tags without calling any enrollment helper. |

### Deadlines, lost-commit recovery, and revocation

- **One-active-challenge window:** Each Node enforces a single active challenge with a **60-second** monotonic `HANDSHAKE_WINDOW` deadline (10-second `HELLO_TIMEOUT` for initial greeting).
- **Lost-commit recovery:** If the network drops after the controller persists `HostBinding` but before `CoreFrame::Commit` reaches the Node, the controller accepts a `mode = "pending"` proof under `core-manual xof v1` **only** when both `node_endpoint` and `node_pqc` match its pinned record, then commits a rotated `pairing_key`.
- **Local-first revocation:** `kleya node revoke HANDLE` takes effect locally first — closing every open session with that Node and persisting `state = "revoked"` so `kleyad` refuses the Node on every capability ALPN (including `capability-e2e`), even across restarts. `kleya` then sends `CoreFrame::Revoke` so the Node drops its own binding; if the Node is offline or does not acknowledge, `kleya` exits `76` while local revocation remains in force and the notice can be repeated later.

---

## 5. ALPN routing, `route_key` multiplexing, and the local stream bridge

Once `kleyad` accepts a QUIC connection, routing depends on the capability's registered `CapabilityDescriptor` (updated atomically with the endpoint's accepted ALPNs so dials to a newly listed capability are never refused):

1. **`kleya/core/1`** is handled internally by `kleyad` (enrollment, capability listing, binary installation, and opaque `CapabilityControl` forwarding), recording each authenticated session's peer role (`controller` vs `node`).
2. **`paired-controller-only` capabilities** (such as `kleya/node/1` → `kleya-noded`): `kleyad` admits an incoming peer only while it holds the `controller` role on an active, PQ-authenticated `kleya/core/1` session for a `paired` `HostBinding` (blocking both unauthenticated peers and Nodes that this host controls).
3. **`capability-e2e` capabilities** (such as `kleya/space/1` → `kleya-spaced`): `kleyad` allows `N:N` dialing via `BusRequest::DialPeer`, refuses revoked Nodes before the capability's own handshake runs, and delivers a **32-byte TLS 1.3 channel binding** extracted via RFC 5705 exporter `EXPORTER-kleya-cap-v1` inside `BusResponse::SessionOpened`. Once the capability completes its inner handshake, it sends `SessionAuthenticated` to raise the connection's pre-auth receive limits.

### Hiding instance identity with encrypted `route_key` routing

Multiple mounted Spaces coexist on a single host under the same ALPN (`kleya/space/1`). Putting a Space name or `SpaceId` in the plaintext TLS ALPN header would leak which hosts share a Space to network observers and relays. Instead:

- Each `kleya-spaced` registers `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`.
- When dialing, `kleyad` writes that 32-byte `route_key` as the first 32 bytes inside the **encrypted QUIC 1-RTT stream**.
- The receiving `kleyad` reads the 32-byte prefix inside the encrypted stream and dispatches the session to the matching `kleya-spaced` registrant without exposing instance metadata on the wire or parsing capability payloads.

### Safe-Rust local stream bridge (`kleyad-streams.sock`)

Rather than passing raw file descriptors over `SCM_RIGHTS` (which would violate the workspace's `unsafe_code = "forbid"` invariant), `kleyad` issues a single-use 32-byte random `StreamClaimToken` (10-second TTL) over `kleyad.sock`. The capability daemon connects to `0600` `kleyad-streams.sock`, verifies same-UID peer credentials (`SO_PEERCRED` / `LOCAL_PEERCRED`), sends the 32 raw token bytes, receives `0x00`, and immediately streams raw bytes 1:1 with the remote QUIC stream over 256 KiB buffers.

---

## 6. Application-layer encryption across Spaces, Nodes, and Updates

### Spaces inner post-quantum peer tunnel (`kleya/space/1`)

Because `kleyad` must remain zero-knowledge with respect to Space keys, `kleya-spaced` runs a full end-to-end post-quantum + symmetric tunnel **inside** the QUIC streams bridged by `kleyad`:

1. **Grant minting (root key stays on workstation):** `kleya` CLI unlocks the root `KeyEnvelope` (`ML-DSA-65 + Ed25519` root signing seeds + 32-byte Space Master Key) strictly on the operator machine, signs a time-bounded `SpaceGrant` (default 24 h, max 720 h), encapsulates the derived domain subkeys (`AttachSubkeys`) under `kleya-spaced`'s ephemeral `ML-KEM-768` public key, delivers them via `CoreFrame::CapabilityControl`, and zeroizes the root key immediately.
2. **Mutual PQ handshake inside `kleya/space/1`:**
   - Dialer sends `(revision, nonce_a, mlkem768_encaps_key_a, SpaceGrant_a)`.
   - Listener verifies both halves (`ML-DSA-65` and `Ed25519`) of `SpaceGrant_a` against `SpaceId`, checks `SpaceGrant_a.member == peer` and `now < expires_at`, encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b)`.
   - Both sides hash `("kleya/space/1", space_id, revision_a, revision_b, nonce_a, nonce_b, mlkem768_encaps_key_a, mlkem768_ct_b, SpaceGrant_a, SpaceGrant_b, channel_binding)` into `transcript` and expand 128 bytes via keyed `BLAKE3-XOF`:
     ```text
     (k_a2b_aead, k_b2a_aead, k_confirm_a, k_confirm_b) =
       BLAKE3::new_keyed(k_wire_psk)
         .update(ss_pq)
         .update(transcript)
         .finalize_xof(128)
     ```
   - Both peers verify `blake3::keyed_hash(k_confirm_*, transcript)` **and** a domain-separated `HybridSignature` (`ML-DSA-65 + Ed25519`) from each peer's `member_public_key` over `transcript`.
3. **Triple-layer confidentiality:** Plaintext Space frames stay confidential if **any one** of `ML-KEM-768` (`ss_pq`), outer QUIC TLS 1.3 (`X25519`), or `k_wire_psk` remains unbroken — and `kleyad` sees only AEAD ciphertext on `kleyad-streams.sock`.
4. **Encrypted framing:**
   - Control messages (`AnnounceSnapshot`, `AnnounceOpHeads`, `AnnounceCredentials`, `RevokeCredentials`, max 64 KiB CBOR) are sealed with `ChaCha20-Poly1305` under `k_a2b_aead` / `k_b2a_aead` using 12-byte counter nonces.
   - Unidirectional bulk chunk/snapshot streams (`0x01 FETCH_CHUNKS`, `0x02 CHUNK_DATA`, `0x03 FETCH_SNAPSHOT`) derive per-stream keys via `blake3::keyed_hash(k_*_aead, stream_id_le)` with sequential 12-byte big-endian frame counter nonces and a **trailing authenticated zero-length EOF frame** so truncated transfers fail closed.

### Spaces at-rest encryption (S3 & local NVMe)

From the 256-bit Space Master Key, `space-core` derives four disjoint domain roots via `blake3::derive_key` with static compile-time context strings:

| Derived root | Context string | Purpose |
|---|---|---|
| `k_obj_root` | `"kleya-space 2026-12 v1 s3-object-prf"` | Derives per-object `ChaCha20-Poly1305` keys (`k_obj = keyed_hash(k_obj_root, object_salt_32b)`) for every S3 record, `.snap`, `.spack`, and `SealedCredentials` packet. |
| `k_name` | `"kleya-space 2026-12 v1 s3-name-mac"` | Maps workspace names, `EndpointId`s, `jj` op IDs, commit certs, and quarantine keys to opaque 64-hex tokens (`leases/ws-<mac>.sealed`, `peers/<mac>.sealed`) so S3 bucket listings leak zero project structure or topology. |
| `k_local_root` | `"kleya-space 2026-12 v1 local-disk-prf"` | Combined with the random salt in the local store's `store.json` to derive memory-only `k_local` encrypting local `redb` values, cached NVMe chunks, and 64 KiB local workspace/scratch upper extents. Stopping `kleya-spaced` leaves all local state unreadable on disk. |
| `k_wire_psk` | `"kleya-space 2026-12 v1 wire-psk"` | Symmetric pre-shared key mixed into the `kleya/space/1` `BLAKE3-XOF` tunnel schedule. |

Inside `.spack` chunk bundles (4–16 MiB), a 40-byte framing prefix (`b"SPK\x01" || u32_be(header_len) || object_salt_32b`) precedes an AEAD-sealed zstd `PackletHeader` (nonce `0`) and independently AEAD-sealed zstd chunk frames (nonce `i + 1`). That lets any host hydrate a single 64 KiB FastCDC chunk via one S3 HTTP `Range` request, decrypt it independently, and verify `blake3(plaintext)` against the expected Merkle digest. Removing a member (`kleya space revoke`) or rotating keys (`kleya space rotate-keys`) rotates Space encryption keys for subsequent uploads while revoking the member's access record (see [Spaces Guide — Removing a member](spaces.md#removing-a-member)). On local hosts, loopback NFSv3 mounts restrict access strictly to the owner UID using a random per-mount `<token>` and, on macOS, an owner-only Unix domain socket (`proto=ticotsord`).

### Nodes data plane (`kleya/node/1`)

- Runs over a dedicated QUIC connection authenticated via `paired-controller-only` (`kleya/core/1`).
- Enforces build-revision checks on the bidirectional control stream and defends mutating operations against replay with a **4,096-entry** op-ID ring recorded on first data-stream arrival.
- Splits data traffic onto role-tagged unidirectional streams (roles `1`–`8`: `INPUT`, `OUTPUT`, `STDERR`, `MACHINE`, `JOB`, `SCRIPT`, `FETCH`, `STORE`).
- Pipe-mode `exec`/`harness` and `copy` streams apply zstd compression (max 8 MiB decoder window; disable with `KLEYA_NO_COMPRESSION=1`). PTY sessions are uncompressed for lowest keystroke latency.
- `kleya node copy` verifies exact byte length and full-file `BLAKE3` digest before `fsync` + atomic rename (and verifies kept prefix `BLAKE3` before streaming the remainder on `--resume`).

### Session grants and release updates

- **Dedicated session store items (`kleya-session-v2`):** Items stored in macOS Keychain, Windows Credential Manager, 1Password, or Azure Key Vault require a detached **3,373-byte** hybrid signature (`3,309`-byte `ML-DSA-65` + `64`-byte `Ed25519`) verified against a pinned **1,984-byte** issuer public key in `~/.config/kleya/session/<preset>.pub` over the canonical compact JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`.
- **Release & binary updates:** `install.sh` fetches exclusively from `https://dl.kleya.dev` verifying `blake3.sum` and Sigstore `cosign` bundles against `.github/workflows/release.yml@refs/tags/<version>`. `kleya update`, `kleya cap enable`, and `kleya node provider enable` fetch release archives from GitHub Releases (`https://api.github.com` or `KLEYA_UPDATE_API_URL`) enforcing **TLS 1.3 minimum with `X25519MLKEM768` preferred first** on `aws-lc-rs`, verifying exact size and `BLAKE3` digest against `blake3.sum` with **zero SHA-256 fallback**.
- **Remote `kleyad` self-update (`CoreFrame::InstallCore`):** Accepted only inside a completed, mutually authenticated `kleya/core/1` session with the Node's controller. Streams up to 256 MiB on a unidirectional stream, checks `BLAKE3` digest and runs `kleyad revision`, preserves `kleyad.previous`, writes `kleyad.pending`, atomically swaps and `exec`s in place, and rolls back automatically (via probation or `kleyad-restore` / `kleyad-unconfirmed`) if no paired handshake confirms the new binary within **2.5 minutes** (`120 s` probation + `30 s` startup grace; `kleya node update` waits up to 4 minutes).

## Related guides

- [Architecture](architecture.md) — process boundaries and workspace crate isolation
- [Capabilities & Plugins](capabilities.md) — full `kleya-ipc` `v1` bus and stream-claim specification
- [Nodes Guide](nodes.md) · [Spaces Guide](spaces.md) · [Credentials Guide](credentials.md)

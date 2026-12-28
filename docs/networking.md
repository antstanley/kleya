# Networking & Encryption

This page describes how Kleya connects machines and what it encrypts, for readers who want to check the design or debug a connection. You do not need it to use Kleya.

In short:

- **No open ports.** Every machine only connects outwards. Two machines behind routers find each other through a relay, and then talk directly if the network allows it.
- **Nobody in between can read the traffic.** A relay passes on encrypted packets and has no keys. The storage provider of a Space sees only encrypted objects.
- **Made for the future.** An attacker can record traffic today and try to decrypt it with a quantum computer later. Kleya therefore adds methods that are made to withstand one ("post-quantum") to the classical ones.

## 1. Transport layer (`iroh` 1.7 QUIC)

Every machine runs one `kleyad`, which makes all connections with [iroh](https://www.iroh.computer/). Programs such as `kleya-noded` and `kleya-spaced` give it their data through local sockets, so all of them share one UDP port.

Between two machines there are up to three separate connections: `kleya/core/1` for pairing and control, `kleya/node/1` for programs, and `kleya/space/1` for Spaces. Such a name is an ALPN, the name of a protocol that the two sides agree on when they connect.

![Transport layer diagram showing a workstation kleyad on the left and a remote Node kleyad on the right, each binding a single iroh 1.7 Endpoint on one UDP socket backed by local kleyad.sock and kleyad-streams.sock Unix sockets. Between the two endpoints, three separate bidirectional QUIC connections carry traffic over direct UDP hole-punching or an encrypted iroh relay with an independent 136 MiB receive window per ALPN: kleya/core/1 in orange for pairing and control, kleya/node/1 in blue for interactive PTYs and exec, and kleya/space/1 in green for bulk Space chunk sync.](assets/networking-transport.svg)

### NAT traversal, relays, and zero-SSH posture

- **Only outbound connections.** `kleyad` opens one `iroh` 1.7 endpoint with the settings of `presets::N0`. It works behind home routers, carrier NAT, company firewalls and in cloud networks that let nothing in. Two machines first meet through a relay and move to a direct path if there is one. Otherwise they stay on the relay.
- **Relays cannot read anything.** They pass on packets that are encrypted with TLS 1.3. They have no keys of hosts, pairings or Spaces.
- **Known addresses save time.** The members of a Space store their relay and addresses in the bucket, encrypted. `kleya-spaced` uses them to connect without looking the other machine up first.
- **No way in on Nodes in AWS.** The security group `kleya-service` lets no connection in, and lets everything out over IPv4. At the first start, `ssh.service`, `sshd.service` and their sockets are switched off, and `/usr/local/libexec/kleya-check-ssh` checks that nothing listens on TCP port 22. Kleya never makes an EC2 key pair.

### Per-ALPN isolation and QUIC flow-control tuning

Each pair of machine and ALPN has its own QUIC connection. A large transfer for a Space therefore cannot slow down what you type in a terminal, or the signals that keep a connection alive.

| Parameter | Value | Purpose |
|---|---|---|
| `STREAM_RECEIVE_WINDOW` | `64 MiB` (`67_108_864` B) | Data that one stream can have under way. Keeps large transfers fast over long distances. |
| `CONNECTION_RECEIVE_WINDOW` | `136 MiB` (`142_606_336` B) | The same for all streams of a connection: `2 × 64 MiB + 8 MiB`, so that control messages still get through. |
| `SEND_WINDOW` | `128 MiB` (`134_217_728` B) | Data that is sent and not yet confirmed, for each connection. |
| `CLOSE_DRAIN_TIMEOUT` | `3 s` | Longest wait for the last data when a connection closes. |
| Heartbeat / silence | `10 s` / `30 s` | A sign of life is sent every 10 seconds. After 30 seconds without one, the connection counts as lost. |
| Parked controller sessions | Up to `16` (`3 s` `Park`/`Parked` probe) | Connections that are kept for the next command, so that it starts at once. |

Commands to different Nodes run side by side. A Node that is switched off holds up only its own commands. `kleyad` connects to at most **32** Nodes at the same time. Further commands wait until one of these answers or its time is over. Commands to the same Node, and pairings, connect one after the other.

### Inbound DoS defense, pre-auth limits, and held-dial fairness

Anybody who knows the ID of a machine can try to connect to it. `kleyad` therefore limits what a machine can use up before it has proved who it is:

- **Little data at first.** A new incoming connection can send **64 KiB** and open **1 bidirectional** and **0 unidirectional** streams. QUIC datagrams are off. The full limits (`136 MiB`, `100` + `100` streams) apply once the other side is known: after `kleya/core/1` is complete, when `kleyad` lets the controller in to a `paired-controller-only` capability, or when a `capability-e2e` capability sends `SessionAuthenticated`.
- **Queues of limited length.** Connections that are not authenticated yet wait in one of three queues: **256** QUIC handshakes (`6 s`), **256** connections for `kleya/core/1` (`6 s`), and **64** `capability-e2e` connections (`20 s`, of which `5 s` for the first stream and its `route_key`). If a queue is full, the source with the most places in it loses its oldest one, so one attacker cannot push everybody else out. A source is an `EndpointId` that a relay has confirmed, an IPv4 address, or an IPv6 `/48` network. Addresses count only after a QUIC Retry has shown that they are real.
- **Repeated failures are ignored.** After **1,024** failed connections from one source within 60 seconds, `kleyad` ignores that source until the 60 seconds are over. It answers at most **64** new connections at a time (each for up to `10 s`), 256 at once and then one every 16 ms, and paired machines on a relay come first. A connection for an unknown ALPN is refused in the QUIC handshake. On launched Nodes, `kleyad.service` can use at most half of the memory (`MemoryMax=50%`).

---

## 2. Cryptographic primitives & hybrid post-quantum design

Kleya uses two post-quantum methods that NIST has standardized, `ML-DSA-65` for signatures and `ML-KEM-768` for key exchange, together with the classical `Ed25519`, `X25519` and `ChaCha20-Poly1305`. **`BLAKE3`** does all hashing and derives all keys. The protocols of the core and of Spaces do not use SHA-256.

| Primitive | Standard / library | Sizes | Used for |
|---|---|---|---|
| **Ed25519** | RFC 8032 (`iroh` / `aws-lc-rs`) | 32 B seed/pub, 64 B sig | `iroh::EndpointId` transport identity; classical half of all hybrid signatures. |
| **ML-DSA-65** | FIPS 204 (`aws-lc-rs`) | 32 B seed, 1,952 B pub, 3,309 B sig | Post-quantum host identity, Space root & member signatures, commit attestations, `kleya-session-v2` issuer attestations. |
| **ML-KEM-768** | FIPS 203 (`aws-lc-rs`) | 1,184 B encaps key, 1,088 B ciphertext, 32 B shared secret | Ephemeral PQ key exchange on `kleya/core/1`, `kleya/space/1`, and `SpaceGrant` subkey wrapping. |
| **ChaCha20-Poly1305** | RFC 8439 (`aws-lc-rs`) | 32 B key, 12 B nonce, 16 B tag | Encryption of `kleya/space/1` streams, of the objects in the bucket (`.sealed`, `.snap`, `.spack`), and of the local store of a Space. |
| **BLAKE3** | `blake3` (hash, `keyed_hash`, `derive_key`, XOF) | 32 B digests and keys, XOF of any length | Fingerprints, keys derived in handshakes and for Spaces, names of objects in the bucket, and checks of files and releases. |
| **TLS 1.3 `X25519MLKEM768`** | RFC 8446 + hybrid PQ group (`aws-lc-rs`) | New for each HTTPS connection | Downloads by `kleya update`, `kleya cap enable` and `kleya node provider enable`. |

Secret keys are wiped from memory when they are no longer needed (`Zeroizing`).

---

## 3. Durable host identity & composite fingerprint

Every machine has two private keys. `kleyad` makes them when it first starts, and keeps them in `~/.config/kleya/daemon/`, or in `/var/lib/kleya/` with `--system-node`:

- `identity`: a 32-byte `Ed25519` seed. Its public key is the `EndpointId` of the machine, 64 hex digits long.
- `pqc_identity`: a 32-byte `ML-DSA-65` seed (FIPS 204) with a public key of 1,952 bytes.

Each time `kleyad` reads these files, it checks that they have the mode `0600`, belong to the right user, and are neither symlinks nor hard links. It never replaces a key that exists.

### Composite host fingerprint

A person can compare one value to check both keys (`kleya daemon fingerprint`, or `kleyad fingerprint --system-node` on a Node):

```text
fingerprint = BLAKE3::derive_key(
  context = "kleya 2026-12-21 host fingerprint v3",
  input   = u32_be(32)   || ed25519_pub_32b
         || u32_be(1952) || mldsa65_pub_1952b
)
```

If you pair with `--enrollment fingerprint` and check these 64 hex digits, you have checked both the key for the connection and the post-quantum key.

---

## 4. Post-quantum enrollment & reconnect (`kleya/core/1`)

A machine and a Node prove to each other who they are over `kleya/core/1`. This happens at the first pairing and again for each new connection, before `kleyad` lets any command for the Node through. The machine that controls the Node is the *controller*. The controller saves the pairing after it has checked the proof of the Node, and the Node saves it after it has checked the answer of the controller.

![Six-step sequence diagram of the post-quantum enrollment handshake on kleya/core/1 between Controller kleyad and Node kleyad: step 1, controller dials QUIC ALPN kleya/core/1; step 2, Node sends revision and Hello with host_id, nonce, and boot; controller generates an ephemeral ML-KEM-768 keypair and 32-byte challenge (sealing a 32-byte secret via its kleya-node provider plugin in secret mode); step 3, controller sends Challenge; Node decrypts the secret via its kleya-enroll helper if in secret mode, encapsulates ML-KEM-768, signs the 4,439-byte transcript with ML-DSA-65, and derives pairing_key, node_proof_key, and ack_key via BLAKE3-XOF; step 4, Node returns Proof; controller verifies signature, fingerprint or secret, and tag, then atomically persists HostBinding; step 5, controller sends Commit with keyed_hash(ack_key, transcript); step 6, Node verifies the tag, persists HostBinding, and confirms Paired.](assets/networking-enrollment.svg)

### Canonical 4,439-byte transcript

Both sides put the same nine values into one *transcript* of exactly **4,439 bytes**. Each value has its length in front, as a 4-byte big-endian number. If anybody changes one of the messages, the two transcripts differ and the pairing fails:

```text
transcript = len_prefixed(
  "kleya/core-enroll/1",   // 19 B domain prefix
  nonce,                   // 32 B launch correlation nonce
  controller_id,           // 32 B controller Ed25519 EndpointId
  node_id,                 // 32 B Node Ed25519 EndpointId
  challenge,               // 32 B fresh controller challenge
  kem_pub,                 // 1,184 B fresh ML-KEM-768 encapsulation key
  kem_ct,                  // 1,088 B fresh ML-KEM-768 ciphertext
  mldsa65_pub,             // 1,952 B Node durable ML-DSA-65 public key
  channel_binding          // 32 B exported from the TLS session of this QUIC connection
)
```

The last value binds the pairing to this one connection, so an attacker cannot pass the messages on through a connection of their own. The Node signs the transcript with its `ML-DSA-65` key (`3,309` bytes). Both sides then derive `(pairing_key, node_proof_key, controller_ack_key)` with `BLAKE3-XOF`. The context string depends on the kind of pairing:

| Mode | `BLAKE3-XOF` context string | Key material input | When used |
|---|---|---|---|
| **Automatic secret** (`--enrollment secret`) | `"kleya 2026-12-21 core-secret xof v1"` | `0x01 \|\| secret_32b \|\| mlkem768_ss \|\| blake3(transcript)` | First-boot cloud VM pairing. Controller seals `secret_32b` via `kleya-node-aws` (`kms:Encrypt` bound to `purpose=kleya/enroll/1`, `instance`, `nonce`, `controller`, and `service`, the endpoint ID of the Node); Node opens it once via `kleya-enroll-aws` (IMDSv2 + `kms:Decrypt`). |
| **Manual fingerprint** (`--enrollment fingerprint`) | `"kleya 2026-12-21 core-manual xof v1"` | `0x00 \|\| mlkem768_ss \|\| blake3(transcript)` | Bare-metal, macOS, container, or zero-IAM cloud pairing. Controller checks all 64 hex digits of the operator-supplied composite BLAKE3 fingerprint in constant time. |
| **Paired reconnect** | `"kleya 2026-12-21 core-rekey xof v1"` | `0x01 \|\| pairing_key \|\| mlkem768_ss \|\| blake3(transcript)` | Every subsequent connection after pairing. Generates fresh ephemeral `ML-KEM-768` forward secrecy and verifies `node_pqc`, fresh `ML-DSA-65` signature, and mutual tags without calling any enrollment helper. |

### Deadlines, lost-commit recovery, and revocation

- **Time limits.** A Node works on one pairing at a time, for at most **60 seconds** (`HANDSHAKE_WINDOW`). The first greeting has to arrive within 10 seconds (`HELLO_TIMEOUT`).
- **If the last message is lost.** The controller may have saved the pairing before its final message reached the Node. It then accepts a proof with `mode = "pending"` from the Node, but **only** if both keys of the Node are the ones it has saved. After that, both sides agree on a new `pairing_key`.
- **Ending the trust.** `kleya node revoke HANDLE` works on your own machine first. It closes every connection with the Node and refuses it from then on for everything, also after a restart. Then it tells the Node, which deletes its side of the pairing. If the Node does not answer, `kleya` exits `76`. The Node is still refused, and you can run the command again later to tell it.

---

## 5. ALPN routing, `route_key` multiplexing, and the local stream bridge

`kleyad` decides by the ALPN where a connection goes:

1. **`kleya/core/1`** stays in `kleyad`: pairing, listing and installing capabilities, and passing on control messages. `kleyad` remembers for each connection whether the other side is the controller or the Node.
2. **`paired-controller-only` capabilities**, such as `kleya/node/1` for `kleya-noded`: `kleyad` lets in only the paired controller of this machine, and only while its `kleya/core/1` connection is open. A Node cannot use this to control the machine that controls it.
3. **`capability-e2e` capabilities**, such as `kleya/space/1` for `kleya-spaced`: any machine can connect, except for a revoked Node. The capability authenticates the other side itself. For that, `kleyad` gives it a **32-byte channel binding**, a value that only the two ends of this TLS 1.3 connection know (RFC 5705 exporter, `EXPORTER-kleya-cap-v1`). When the capability is satisfied, it sends `SessionAuthenticated`, and `kleyad` raises the limits.

### Hiding instance identity with encrypted `route_key` routing

One machine can have several Spaces open, all under the ALPN `kleya/space/1`. The ALPN is not encrypted. If it named the Space, a relay or anybody on the network could see which machines share one. Instead:

- Each `kleya-spaced` registers a `route_key`: `blake3::derive_key("kleya/space-route/1", space_id)`, where `space_id` is the ID of the Space as text of 64 hex digits.
- The machine that connects sends these 32 bytes first, inside the **encrypted** stream.
- `kleyad` on the other side reads them and passes the connection to the `kleya-spaced` with the same `route_key`.

### Safe-Rust local stream bridge (`kleyad-streams.sock`)

A capability gets the data of a stream through the socket `kleyad-streams.sock`, not through a file descriptor from `kleyad`, because Kleya has no `unsafe` code. `kleyad` first sends it a token of 32 random bytes, which works once and for 10 seconds. The capability connects to the socket, sends the token, and gets `0x00` back. From then on it reads and writes the stream directly. Only programs of the same user can open the socket. See [the exact steps](capabilities.md#5-accepting-sessions-and-claiming-quic-streams-on-kleyad-streamssock).

---

## 6. Application-layer encryption across Spaces, Nodes, and Updates

### Spaces inner post-quantum peer tunnel (`kleya/space/1`)

`kleyad` must not know the keys of a Space. So two `kleya-spaced` encrypt their traffic a second time, inside the connection that `kleyad` makes for them:

1. **Access for a limited time.** The root key of a Space stays on your own machine. There, `kleya` opens it, signs a `SpaceGrant` (24 hours by default, 720 at most), and derives the keys that the member needs. It encrypts them for the `kleya-spaced` of that member with `ML-KEM-768`, sends them, and wipes the root key from memory.
2. **Handshake between two members.** Both need the same generation of the keys of the Space, which `key_id` names. If they have different ones, they stop:
   - The side that connects sends `(revision, nonce_a, mlkem768_encaps_key_a, SpaceGrant_a, key_id_a)`.
   - The other side verifies both halves (`ML-DSA-65` and `Ed25519`) of `SpaceGrant_a` against `SpaceId`, checks `SpaceGrant_a.member == peer` and `now < expires_at`, encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b, key_id_b)`.
   - Both sides hash `("kleya/space/1", space_id, revision_a, revision_b, nonce_a, nonce_b, mlkem768_encaps_key_a, mlkem768_ct_b, SpaceGrant_a, SpaceGrant_b, channel_binding, key_id_a, key_id_b)` into `transcript` and expand 128 bytes via keyed `BLAKE3-XOF`:
     ```text
     (k_a2b_aead, k_b2a_aead, k_confirm_a, k_confirm_b) =
       BLAKE3::new_keyed(k_wire_psk)
         .update(ss_pq)
         .update(transcript)
         .finalize_xof(128)
     ```
   - Both peers verify `blake3::keyed_hash(k_confirm_*, transcript)` **and** a domain-separated `HybridSignature` (`ML-DSA-65 + Ed25519`) from each peer's `member_public_key` over `transcript`.
3. **Three layers.** The contents of a Space stay secret as long as **any one** of these holds: `ML-KEM-768` (`ss_pq`), the TLS 1.3 of the connection, or the shared key of the Space (`k_wire_psk`). `kleyad` sees only encrypted data.
4. **Messages and streams:**
   - Control messages (`AnnounceSnapshot`, `AnnounceOpHeads`, `AnnounceCredentials`, `RevokeCredentials`, max 64 KiB CBOR) are sealed with `ChaCha20-Poly1305` under `k_a2b_aead` / `k_b2a_aead` using 12-byte counter nonces.
   - Unidirectional bulk chunk/snapshot streams (`0x01 FETCH_CHUNKS`, `0x02 CHUNK_DATA`, `0x03 FETCH_SNAPSHOT`) derive per-stream keys via `blake3::keyed_hash(k_*_aead, stream_id_le)` with sequential 12-byte big-endian frame counter nonces and an **empty frame at the end**, so that a transfer that was cut off is noticed.

### Spaces at-rest encryption (S3 & local NVMe)

A Space has a master key of 256 bits. Four keys for different purposes are derived from it, each with `blake3::derive_key` and a fixed context string. `k_obj_root` and `k_wire_psk` also depend on the current generation of the keys, so they change when you [change the keys](spaces.md#changing-the-keys). `k_name` and `k_local_root` stay the same:

| Derived root | Context string | Purpose |
|---|---|---|
| `k_obj_root` | `"kleya-space 2026-12 v1 s3-object-prf"` | Derives per-object `ChaCha20-Poly1305` keys (`k_obj = keyed_hash(k_obj_root, object_salt_32b)`) for every S3 record, `.snap`, `.spack`, and `SealedCredentials` packet. |
| `k_name` | `"kleya-space 2026-12 v1 s3-name-mac"` | Maps workspace names, `EndpointId`s, `jj` op IDs, commit certs, and quarantine keys to opaque 64-hex tokens (`leases/ws-<mac>.sealed`, `peers/<mac>.sealed`) so that a list of the bucket shows no names. |
| `k_local_root` | `"kleya-space 2026-12 v1 local-disk-prf"` | Combined with the random salt in the local store's `store.json` to derive memory-only `k_local` encrypting local `redb` values, cached NVMe chunks, and 64 KiB local workspace/scratch upper extents. The key is only in memory, so the files cannot be read without the keys of the Space. |
| `k_wire_psk` | `"kleya-space 2026-12 v1 wire-psk"` | Symmetric pre-shared key mixed into the `kleya/space/1` `BLAKE3-XOF` tunnel schedule. |

Files are cut into pieces (chunks), and many of them are stored together in one `.spack` object of about 8 MiB, at most 16 MiB. It starts with 56 bytes that are not encrypted: a magic number (`b"SPK\x01"`), the length of the header, a salt of 32 bytes, and the `key_id` of 16 bytes. Then come the encrypted header (nonce `0`) and the chunks, each compressed with zstd and encrypted on its own (nonce `i + 1`). A machine can therefore fetch a single chunk with one HTTP `Range` request, decrypt it, and compare it with its expected BLAKE3 digest.

Removing a member (`kleya space revoke`) or changing the keys (`kleya space rotate-keys`) gives the Space new keys for everything that is stored from then on. See [Removing a member](spaces.md#removing-a-member) for what a removed member can still read.

A Space is open as a folder through an NFS server that only this machine can reach. Only you can use it: each mount has a random token in its path, and on macOS the server listens on a Unix socket that belongs to you (`proto=ticotsord`).

### Nodes data plane (`kleya/node/1`)

- **One connection of its own**, which `kleyad` gives only to the paired controller.
- **The same version on both sides.** The first message carries the build revision, and a different one ends the session.
- **Nothing runs twice.** Each operation has an ID. The Node remembers the last **4,096** and refuses one that it has seen, so a recorded message cannot be played again.
- **A stream for each kind of data.** The first byte of a one-way stream says what it carries (roles `1`–`9`): `INPUT`, `OUTPUT`, `STDERR`, `MACHINE`, `JOB`, `SCRIPT`, `FETCH`, `STORE` and `LIBRARY`.
- **Compression.** `node exec` and `node harness` without `--pty`, and `node copy`, compress with zstd (window of at most 8 MiB). `KLEYA_NO_COMPRESSION=1` turns that off. A terminal is never compressed, so that typing stays fast.
- **Copied files are checked.** `kleya node copy` compares the length and the BLAKE3 digest of the whole file before it puts it in place. With `--resume` it first checks the part that is already there.

### Session grants and release updates

- **Credentials from a password store (`kleya-session-v2`).** An entry in macOS Keychain, Windows Credential Manager, 1Password or Azure Key Vault needs a separate signature of **3,373 bytes** (`3,309` for `ML-DSA-65` and `64` for `Ed25519`). It has to fit the public key of **1,984 bytes** in `~/.config/kleya/session/<preset>.pub`. What is signed is the compact JSON `["kleya-session-v2", preset, provider, selector, grant]`.
- **Installing.** `install.sh` downloads only from `https://dl.kleya.dev`. It checks `blake3.sum`, and with `cosign` also the signatures of `.github/workflows/release.yml@refs/tags/<version>`.
- **Updating.** `kleya update`, `kleya cap enable` and `kleya node provider enable` download from GitHub Releases (`https://api.github.com`, or `KLEYA_UPDATE_API_URL`). They need **TLS 1.3**, prefer the key exchange `X25519MLKEM768`, and compare size and BLAKE3 digest with `blake3.sum`. A file without a BLAKE3 digest is refused.
- **Updating `kleyad` on a Node (`CoreFrame::InstallCore`).** Only the paired controller can do this. The Node takes a file of at most 256 MiB, checks its BLAKE3 digest and runs `kleyad revision`. It keeps the old program as `kleyad.previous`, and then restarts into the new one. If the controller does not reach the new `kleyad` within **2.5 minutes** (`120 s`, and `30 s` for the start), the old one comes back. `kleya node update` waits up to 4 minutes.

## Related guides

- [Architecture](architecture.md): which programs there are, and how they are kept apart
- [Capabilities & Plugins](capabilities.md): the exact messages between `kleyad` and a capability
- [Nodes Guide](nodes.md) · [Spaces Guide](spaces.md) · [Credentials Guide](credentials.md)

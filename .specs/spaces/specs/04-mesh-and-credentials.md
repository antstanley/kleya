# 04 — End-to-End Peer Tunnel over `kleyad`, Key Management and Attached Credentials

**Status:** Draft · **Date:** 2026-12-24 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../11-credentials-and-sso.md`](../../11-credentials-and-sso.md) and [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md).

Hosts mounting the same Space form an `N:N` authenticated peer mesh on ALPN `kleya/space/1` transported by local `kleyad` while keeping Space encryption keys and end-to-end authentication strictly inside `kleya-spaced`. Operator-approved credentials and identities attach to the Space through encrypted, expiring in-memory grants rather than files inside the mount.

---

## Responsibilities

1. Store Space root hybrid signing (`ML-DSA-65` + `Ed25519`) and master encryption keys in operator-local credential stores unlocked exclusively by `kleya` CLI without cloud KMS dependencies.
2. Register `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` on `kleyad.sock` so multiple mounted Spaces coexist on one `kleyad` without leaking `SpaceId` in plaintext ALPN, and authenticate peer sessions end-to-end inside `kleya-spaced` using `SpaceGrant` (`HybridSignature`), `ML-KEM-768`, `kleyad`'s 32-byte QUIC `channel_binding`, and `k_wire_psk`.
3. Discover peers across geographies via encrypted `peers/<endpoint_mac>.sealed` records containing `relay_url` and direct address hints passed to `kleyad`'s `DialPeer` bus RPC.
4. Deliver verified, expiring credential presets (`github`, `agent`, `aws`, `gcp`, `azure`, `cloudflare`, `git`) and per-workspace VCS author and signing identities to agent processes in memory.

---

## Key management and `SpaceGrant` enrollment

`kleya space init <name> --bucket <bucket>` generates a hybrid `ML-DSA-65 + Ed25519` root signing keypair (`aws_lc_rs::signature::{PqdsaKeyPair, ML_DSA_65, ML_DSA_65_SIGNING}` persisted as its 32-byte FIPS 204 seed and reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`, plus `aws_lc_rs::signature::ED25519`; `SpaceId` is the 64-char hex `BLAKE3` digest of the canonical `HybridSigningPublicKey`) and a 32-byte Space Master Key using OS CSPRNG (`aws_lc_rs::rand::SystemRandom`), storing `KeyEnvelope` in the configured local store (`~/.config/kleya/spaces/<name>.key` at mode `0600` inside a `0700` directory for `file`, `macos-keychain` service `dev.kleya.space.<name>` with account `<space_id>`, `op` selector read via `op read <key_selector>`, or `windows-credential-manager` under WSL/Windows).

Neither `kleyad` nor any `kleya-spaced` daemon ever retains the root signing private keys or raw Master Key:

- Each `kleya-spaced` instance generates an ephemeral daemon-scoped `HybridSigningPublicKey` pair and `ML-KEM-768` encapsulation keypair in `Zeroizing` RAM, and queries local `kleyad` (`BusRequest::HostInfo`) for the host's `IrohEndpointId`. When a Space is suspended, the daemon keeps the signing key pair and replaces the encapsulation key pair ([`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry)).
- On the operator workstation, `kleya space mount` unlocks `KeyEnvelope` once in `kleya`, queries `SpaceIpcRequest::EnrollInfo` from local `kleya-spaced` over `caps/spaces/<space>.sock`, mints a root-signed `SpaceGrant` binding `(host_endpoint_id, member_public_key)`, encapsulates the derived domain subkeys under `mlkem768_encaps_key`, sends `SpaceIpcRequest::AttachGrant` over `caps/spaces/<space>.sock`, and zeroizes the root keys before exiting. Before it signs a grant, here and for a remote Node, `kleya` reads the access record from the store through `kleya-spaced worker` and wraps the keys of the current generation. The grant names that generation by its `key_id` and lists the revocations of the member and of everybody in that record. The daemon stores its `PeerPresence` and then reads the record itself. If the record is newer than its new grant names, and has no delivery for it, the daemon refuses the grant with `KeysNotDelivered`. `kleya` then repeats both steps, up to `ACCESS_ATTEMPTS_MAX` times. If the record ends the new grant, because the member was revoked meanwhile, the daemon refuses it with `GrantRevoked`, and `kleya` does not repeat. If the member was revoked earlier, `kleya` says on stderr that this gives it access again.
- On a remote Node, `kleya space attach <space> --node <handle> [--ws <ws>] [--grant-ttl-hours <hours>]` (or `kleya launch --space <space> [--ws <ws>]`) ensures `kleya-spaced` is installed and enabled via `kleyad` (`kleya/core/1`), has `kleyad` [start the daemon of the Space](../../core/specs/04-supervision-and-updates.md#rights-to-control-units), forwards `SpaceIpcRequest::EnrollInfo` inside `CoreFrame::CapabilityControl` over the paired `kleya/core/1` session to obtain `(IrohEndpointId, HybridSigningPublicKey, mlkem768_encaps_key)`, refuses an `IrohEndpointId` other than the `node_endpoint` of the binding with exit `74`, signs a bounded `SpaceGrant` (`expires_at` default 24 hours, scoped to `<ws>` when provided), encapsulates `AttachSubkeys` (`SpaceDomainKeys` + `root_public_key` + optional `ScopedS3Credentials`) inside `sealed_subkeys_b64` under `aws_lc_rs::kem::ML_KEM_768`, and forwards `SpaceIpcRequest::AttachGrant` (carrying `SpaceConfig`, `SpaceGrant`, `mlkem768_ciphertext_b64`, and `sealed_subkeys_b64`) directly to remote `kleya-spaced` via `CoreFrame::CapabilityControl`. `kleyad` forwards the payload verbatim without decrypting Space keys or S3 credentials.
- Remote `kleya-spaced` holds decrypted subkeys in `Zeroizing` memory. If `kleya-spaced` restarts or the Node reboots, the operator re-attaches or refreshes the grant; letting `SpaceGrant.expires_at` pass, or revoking the grant, ends mesh admission, unmounts the Space and locks its local store ([`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry)), and the store-time rule ends the grant's authority to write records, at once after a revocation and within `RECORD_TIME_SKEW_SECONDS` after expiry. Neither removes access to the bucket. To remove a member at once, run `kleya space revoke` and remove its bucket credentials or role. Until the second is done it can delete and overwrite objects, and it can read content stored before the revocation (see [Access record and key generations](03-sparse-storage-and-s3.md#access-record-and-key-generations)). `kleya node revoke` makes the revoking host refuse the Node on `kleya/space/1` and deliver no further grants to it. It does not end a `SpaceGrant` the Node already holds, because that needs the root key of the Space. `kleya space revoke <space> --node <handle>` ends it, one Space at a time, and also takes a handle that is already revoked. Until then other members admit the Node, at the latest until `SpaceGrant.expires_at`. Neither command removes the Node's access to the bucket.

---

## Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`)

`kleyad` opens dedicated per-peer QUIC connections on `kleya/space/1` and bridges each stream 1:1 over `kleyad-streams.sock`. Inside those streams, `kleya-spaced` runs an end-to-end post-quantum + symmetric tunnel so neither `kleyad` nor bare `Ed25519`/`X25519` outer transport is a single point of failure.

**Connecting.** After an attach and then every `PEER_REFRESH_SECONDS`, `kleya-spaced` lists `peers/` and reads the records that have changed, at most the 1,024 stored last (`PEER_RECORDS_MAX`). It dials every verified peer that has a live grant and the same `key_id` and to which it has no outgoing session, most recently updated first, up to 64 sessions (`OUTBOUND_PEERS_MAX`). Dialing runs in the background and delays neither the attach nor a read. A peer that does not answer within 30 seconds, or refuses, is tried again at the next refresh. A host stores its presence before other hosts can reach it, so one that dials it in that moment succeeds only at the next refresh. The relay URL and direct addresses in a presence come from `kleyad`'s `HostInfo`; without an answer within 2 seconds the presence carries none. A host fetches only over sessions that it dialed, so two hosts may hold one session in each direction; `online_peers` counts them as one peer.

**Tunnel.**

1. **Post-quantum mutual greeting.**
   - Dialer sends `(revision, nonce_a, mlkem768_encaps_key_a, SpaceGrant_a)` on the first bridged bidirectional control stream.
   - Listener verifies `SpaceGrant_a` (`ML-DSA-65` and `Ed25519` must both pass against `SpaceId`, `SpaceGrant_a.member` matches `peer` from `kleyad`'s `SessionOpened`, and `now < SpaceGrant_a.expires_at`), encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b)`, which the dialer verifies under the same rules.
   - Both sides combine `channel_binding` (the 32-byte QUIC TLS 1.3 `EXPORTER-kleya-cap-v1` value delivered by `kleyad` in `SessionOpened`) into `transcript = blake3::hash(len_prefixed(b"kleya/space/1", space_id, revision_a, revision_b, nonce_a, nonce_b, mlkem768_encaps_key_a, mlkem768_ct_b, SpaceGrant_a, SpaceGrant_b, channel_binding, key_id_a, key_id_b))`, and expand 128 bytes from `BLAKE3-XOF`: `blake3::Hasher::new_keyed(&k_wire_psk).update(&ss_pq).update(transcript.as_bytes()).finalize_xof()` -> `(k_a2b_aead, k_b2a_aead, k_confirm_a, k_confirm_b)`.
   - Both sides exchange and verify `blake3::keyed_hash(&k_confirm_*, transcript.as_bytes())` plus a domain-separated `HybridSignature` by each peer's `member_public_key` over `transcript` before admitting any Space frame. Confidentiality holds if any one of `ML-KEM-768`, `X25519`, or `k_wire_psk` holds; `kleyad` sees only AEAD ciphertext on `kleyad-streams.sock`.
   - After verifying the dialer, the listener sends `SessionAuthenticated` to `kleyad` and serves fetch streams only once `kleyad` has answered `Ok`. On any other answer it drops the session. Until then `kleyad` buffers at most 64 KiB from the dialer and accepts only the control stream.
   - The listener sends `CloseSession` whenever it drops an incoming session: the control stream could not be claimed, the handshake failed or timed out, its session table is full, the control stream ended, a grant expired or was revoked, the two hosts are on different key generations, or the Space is unmounted. Failed sessions therefore do not keep connections open on `kleyad`.
   - Each greeting also carries the sender's current `key_id`. `transcript` ends with both, `key_id_a` and `key_id_b`, as length-prefixed fields of 16 bytes. The handshake fails if the two differ, or if either grant is ended by the access record of the other side. If they differ, both sides read the access record at once. The ID is a hint and changes nothing by itself. When a host accepts a new access record, it closes its sessions with revoked members and with hosts on another generation, on `kleyad` too, and does not wait for `kleyad` to answer. A session whose handshake overlaps with the new record is checked again before it is used.
2. **Encrypted control frames (`ControlFrame` in [`canonical-types.schema.json`](canonical-types.schema.json), max 64 KiB length-prefixed CBOR sealed under `k_a2b_aead` / `k_b2a_aead` with 12-byte counter nonces).**
   - `AnnounceSnapshot { slice, workspace, epoch, seq, snapshot_b3, inline_small_tree }`
   - `AnnounceOpHeads { added: Vec<String>, removed: Vec<String> }`
   - `AnnounceCredentials { generation, expires, sealed_b3 }`
   - `RevokeCredentials { generation }`
3. **Unidirectional role-tagged streams (claimed from `kleyad-streams.sock` and AEAD-framed under per-stream keys derived via `blake3::keyed_hash(&k_*_aead, &stream_id_le)` with sequential 12-byte big-endian frame counter nonces and a trailing authenticated zero-length EOF frame so truncated streams fail closed).**
   - `0x01 FETCH_CHUNKS` / `0x02 CHUNK_DATA`: requester sends up to 1,024 `Blake3Digest` entries; responder streams length-framed zstd-compressed chunks.
   - `0x03 FETCH_SNAPSHOT`: streams `.snap` bytes directly from the lease-holder before S3 packlet flush completes.
   - Opening a stream (`BusRequest::OpenStream` through claim) always runs to completion in a daemon-owned task, even when the requester has gone away; an unwanted stream is then dropped. Cancelling midway would leave a `StreamReady` reply queued on the shared session socket for the next caller. Once claimed, a stream can be cancelled at any time by dropping it. If `kleyad` does not answer within `HYDRATION_ATTEMPT_TIMEOUT_MS`, or the exchange breaks off, the peer session ends, because the reply could still arrive. The next refresh dials the peer again.

Admission to the tunnel does not make a peer's data authoritative. Announcements are hints, and every snapshot or chunk is accepted only by a digest reached from a record accepted from the store.

---

## Space-attached credentials and identities

Space configuration declares public identity bindings (`SessionSources` from [`../../canonical-types.schema.json`](../../canonical-types.schema.json)) and an optional `AuthorIdentity` template (for example, `author_name = "Kleya ({workspace})"`, `author_email = "alice+{workspace}@example.com"`).

- **Issuance.** `kleya space creds sync <space> --preset <preset>... [--persist-s3] [--node <handle>]` runs Kleya's two-phase `describe` and interactive stderr confirmation flow inside `kleya` CLI, verifies returned identities and expiries, packs the combined `SessionPacket` (`<= 48 KiB`), seals it under `ChaCha20-Poly1305` with the keys of the current generation as `SealedCredentials`, delivers it to local or paired-Node `kleya-spaced` for broadcast over `kleya/space/1`, and optionally writes `grants/current.sealed` to S3 when `--persist-s3` is passed.
- **Zero filesystem exposure.** `kleya-spaced` never exposes credentials as files inside the NFS mount, preventing `jj` working-copy auto-snapshots and `git add` from capturing secrets.
- **Consumption.** `kleya space exec --ws <ws> <space> -- <program> [args...]` connects to `caps/spaces/<space>.sock`, verifies `now < packet.expires` when a `SessionPacket` is active, injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, and wires `kleya space sign-commit` (`KLEYA_SPACE`, `KLEYA_WORKSPACE`, `GIT_CONFIG_*`, `JJ_CONFIG`) for `git` and `jj` when `commit_signing` is enabled so rotating `GH_TOKEN` or credentials on the operator machine updates subsequent commands immediately.
- **Git push, fetch, and unattended commit signing.** Unattended remote Nodes push and fetch over HTTPS using an expiring `github` (`GH_TOKEN`) grant while signing `git` and `jj` commits locally through `kleya-spaced`'s memory-only per-(workspace, epoch) `mldsa65-ed25519` subkey (`CommitSigningCert` + `CommitAttestation`, see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj)). Live `ssh-agent` forwarding remains an explicit opt-in override only while the operator peer stays connected.
- **Revocation.** `kleya space creds revoke <space> [--node <handle>]` instructs local or paired-Node `kleya-spaced` to delete `grants/current.sealed` from S3, zeroize its active in-memory credential packet immediately, and broadcast `RevokeCredentials` to all connected peers, which zeroize the in-memory packet upon receipt. It does not end membership: that is what `kleya space revoke` does (see [Revoking access and rotating keys](06-ipc-and-daemon.md#revoking-access-and-rotating-keys)).

---

## Assumptions and open questions

**Assumptions**

- S3 access from remote Nodes uses either temporary STS/R2 credentials supplied during `kleya space attach` or an instance role scoped strictly to `s3://<bucket>/<prefix>/*` (never a Space KMS decrypt role). It allows reading, writing, deleting and listing objects under the prefix. It does not allow deleting object versions, writing replicas, or changing bucket settings.
- Opening a stream through local `kleyad` is cheap compared with a round trip, so opening them one after another for each peer does not limit throughput. Between two `kleyad` processes on one machine, one open takes about 0.1 ms. With 50 ms of round trip added between them and 16 requests at once, 323 to 344 streams a second were opened, with a 99th percentile below 3 ms in nine of ten runs and 24 ms in the other. A peer accepts 100 streams at once on one connection (`AUTHENTICATED_STREAMS_MAX`). At 50 ms that allowed about 920 opens a second, and opens began to wait at about 32 requests at once (`crates/space-daemon/tests/daemon_e2e/stream_cost.rs`, 2026-12-23).

**Decisions**

- *End-to-end Space encryption above `kleyad`.* **Keep `ML-KEM-768` + `k_wire_psk` + `SpaceGrant` authentication inside `kleya-spaced` rather than delegating Space decryption to `kleyad`.** Preserves zero-knowledge isolation in `kleyad` so Core remains a thin transport router with zero Space key material.
- *Out-of-mount credential delivery.* **Deliver Space grants only through `caps/spaces/<space>.sock` and `kleya space exec` process environments.** Jujutsu snapshots untracked files into commit storage automatically on every command, making in-tree secret files unsafe even temporarily.
- *Per-(workspace, epoch) hybrid commit-signing subkeys.* **Mint memory-only `mldsa65-ed25519` workspace signing subkeys attested by `CommitSigningCert`, emit native OpenSSH `SSHSIG` signatures for `git` and `jj` alongside detached post-quantum `CommitAttestation` records, and zeroize keys on lease release or epoch fencing.** Keeps unattended cloud-agent commits cryptographically attributable without forwarding a persistent operator `ssh-agent`.

**Open questions**

- (None at this stage.)

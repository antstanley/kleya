# 01 — Host Identity and Post-Quantum Enrollment

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

Every machine running `kleyad` maintains one durable composite host identity (`Ed25519` + `ML-DSA-65`) and authenticates controller-to-Node trust relationships over ALPN `kleya/core/1` before routing any `paired-controller-only` capability traffic. See [`canonical-types.schema.json`](canonical-types.schema.json) for `HostBinding`, `NodeKind`, `CoreFrame`, `EnrollOpenRequest`, and `EnrollOpenResponse`.

---

## Responsibilities

1. Persist durable `Ed25519` (`identity`, 32-byte seed) and FIPS 204 `ML-DSA-65` (`pqc_identity`, 32-byte seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`) keys under owner-only `0600`, single-link, non-symlink, owner-UID verification, refusing silent rotation once pinned.
2. Derive the 64-character lowercase hex composite host fingerprint via `blake3::Hasher::new_derive_key("kleya 2026-12-21 host fingerprint v3")` over four-byte big-endian length-prefixed `(ed25519_public_32b, mldsa65_public_1952b)`.
3. Execute the `Challenge` → `Proof` → `Commit` → `Paired` post-quantum enrollment and reconnect handshake on `kleya/core/1`.
4. Delegate optional cloud-native `--enrollment secret` envelope opening on remote Nodes to a trusted one-shot `enroll-provider/v1` helper (`kleya-enroll-<provider>`) without linking any cloud SDK into `kleyad`.
5. Enforce revocation, one-active-challenge 60-second monotonic deadlines, and zero secret leakage into user data, tags, argv, config, or tracing.

---

## Post-quantum `kleya/core/1` handshake

On every fresh `kleya/core/1` control stream after revision announcements and `CoreFrame::Hello { host_id, nonce, boot }`, the controller generates a fresh single-use FIPS 203 `ML-KEM-768` decapsulation key (`1,184`-byte encapsulation key) and 32-byte random challenge:

1. **Automatic enrollment (`secret`).** When `HostBinding.state == "pending"` and `enrollment == "secret"`, the controller seals a fresh 32-byte random secret via the active compute provider plugin's `EnrollmentSeal` RPC (for `kleya-node-aws`, KMS encryption context binding purpose, target instance ARN, launch nonce, and both `EndpointId`s) and sends `CoreFrame::Challenge`. On the Node, `kleyad` invokes its configured `enroll-provider/v1` helper (`/opt/kleya/bin/kleya-enroll-<provider>`, verified for owner UID, non-group/world-writable mode, and non-symlink path) once with an `EnrollOpenRequest` on stdin (30-second timeout, `64 KiB` output cap) and reads `EnrollOpenResponse` carrying the 32-byte base64 secret into `Zeroizing` memory. The Node encapsulates `ML-KEM-768` (`1,088`-byte ciphertext, 32-byte `mlkem768_ss`), signs the `4,439`-byte length-prefixed canonical transcript `("kleya/core-enroll/1", nonce, controller_id, node_id, challenge, kem_pub, kem_ct, mldsa65_pub, channel_binding)` with its durable `ML-DSA-65` key (`3,309`-byte signature), derives `(pairing_key, node_proof_key, controller_ack_key)` via `BLAKE3-XOF` under context `"kleya 2026-12-21 core-secret xof v1"` over `0x01 || secret || mlkem768_ss || blake3::hash(transcript)`, and answers `CoreFrame::Proof`.
2. **Explicit fingerprint enrollment (`fingerprint`).** Available for any compute type (cloud VM, bare-metal server, container, or macOS Node) with zero cloud SDK or enrollment helper dependency. The operator obtains the 64-hex composite `BLAKE3` fingerprint out-of-band (`kleyad fingerprint` or `kleya daemon fingerprint`). The handshake runs without an envelope under `"kleya 2026-12-21 core-manual xof v1"` over `0x00 || mlkem768_ss || blake3::hash(transcript)`. The controller checks decoded byte lengths before transcript construction, verifies the `ML-DSA-65` signature, compares all 64 hex digits of the composite fingerprint, and checks the `blake3::keyed_hash` tag in constant time.
3. **Commit and paired reconnect.** Before sending `CoreFrame::Commit`, the controller atomically persists `HostBinding` (`state = "paired"`, `node_endpoint`, `node_pqc`, `pairing_key`) and sends `blake3::keyed_hash(controller_ack_key, transcript)`. The Node verifies the tag, persists its matching binding, and replies `CoreFrame::Paired`. Every subsequent reconnect derives fresh session keys under `"kleya 2026-12-21 core-rekey xof v1"` over `0x01 || pairing_key || mlkem768_ss || blake3::hash(transcript)`, verifying `node_pqc`, the fresh `ML-DSA-65` transcript signature, and mutual tags without invoking any enrollment helper or rewriting `HostBinding`.
4. **Lost commit recovery and revocation.** If `CoreFrame::Commit` is lost during enrollment, the controller accepts `CoreFrame::Proof` with `mode = "pending"` under `"kleya 2026-12-21 core-manual xof v1"` only when both `node_endpoint` and `node_pqc` match its pinned record, rotating and committing `pairing_key`. `CoreFrame::Revoke` persists `state = "revoked"` on the Node before acknowledging and closes all sessions for that controller. After its answer to `Revoke`, or a refused enrollment secret, the Node keeps the connection until the controller closes it or `CLOSE_DRAIN_TIMEOUT` (3 seconds) passes, so that the answer is not lost.
5. **Channel binding.** `channel_binding` is the 32-byte TLS 1.3 exporter value (`EXPORTER-kleya-cap-v1`) of the QUIC connection that carries the handshake. Each end computes it from its own connection and never sends it. A handshake passed between two connections therefore fails on both ends, and a completed one vouches for every later frame on the same connection, including `CoreFrame::InstallCore`.

---

## One-shot workload enrollment helper (`enroll-provider/v1`)

- **Invocation:** `kleyad` spawns `/opt/kleya/bin/kleya-enroll-<provider>` with no secret argv or environment variables, writes one UTF-8 JSON line (`EnrollOpenRequest { protocol: "enroll-provider/v1", delivery_key, host_id, nonce, controller, node_endpoint, envelope_b64 }`) to stdin, closes stdin, and reads one UTF-8 JSON line (`EnrollOpenResponse`) from stdout within 30 seconds (`<= 64 KiB`).
- **AWS reference helper (`kleya-enroll-aws`):** Links only `aws-config` (IMDSv2) and `aws-sdk-kms` (`Decrypt`), reconstructs the instance ARN exclusively from local IMDSv2 metadata (`WorkloadIdentity`), verifies `WorkloadIdentity.instance == host_id`, verifies `response.key_id == delivery_key`, and zeroes plaintext buffers before exiting. Run with the single argument `--version` it prints its name and version and exits without reading stdin.

---

## Assumptions and open questions

**Assumptions**

- Host state directories (`/var/lib/kleya` on Linux Nodes, `~/.config/kleya/daemon` on workstations) reside on local filesystems supporting atomic `rename` and POSIX `0600`/`0700` permissions.

**Decisions**

- *Out-of-process `enroll-provider/v1` helper.* **Run cloud workload secret decryption in a tiny standalone helper (`kleya-enroll-aws`) invoked once by `kleyad` on first boot.** Removes all AWS SDK dependencies from `kleyad` while keeping AWS IMDSv2 + KMS decrypt isolated from `kleya-node-aws`'s workstation-only EC2 SDKs.
- *Provider-neutral `HostBinding`.* **Generalize `RemoteBinding` into `HostBinding` carrying `node_kind` (`NodeKind`: `aws-ec2`, `bare-metal`, `macos`, `container`) and optional provider coordinates.** Allows bare-metal Linux servers, Mac Studios, and non-AWS cloud VMs to enroll into `kleyad` using identical post-quantum trust semantics.
- *Zero legacy `ProofMode::Upgrade` in `kleya/core/1`.* **Require `node_pqc` and `pairing_key` on every paired `HostBinding` under `kleya/core/1`.** Early-stage development imposes no obligation to preserve bare-`Ed25519` upgrade paths.
- *Handshake bound to its connection.* **Include the TLS exporter value in the signed transcript.** Frames after the handshake are protected by TLS, whose peer identity is `Ed25519` alone. Without the binding, a break of `Ed25519` would let a genuine handshake authorize someone else's frames.

**Open questions**

- (None at this stage.)

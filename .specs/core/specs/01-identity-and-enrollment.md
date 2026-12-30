# 01 — Host Identity and Post-Quantum Enrollment

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** core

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
4. **Lost commit recovery.** If `CoreFrame::Commit` is lost during enrollment, the controller accepts `CoreFrame::Proof` with `mode = "pending"` under `"kleya 2026-12-21 core-manual xof v1"` only when both `node_endpoint` and `node_pqc` match its pinned record, rotating and committing `pairing_key`. After it refuses an enrollment secret, the Node keeps the connection open until the controller closes it or `CLOSE_DRAIN_TIMEOUT` (`3 s`) passes, so that the answer is not lost.
5. **Channel binding.** `channel_binding` is the 32-byte TLS 1.3 exporter value (`EXPORTER-kleya-cap-v1`) of the QUIC connection that carries the handshake. Each end computes it from its own connection and never sends it. A handshake passed between two connections therefore fails on both ends, and a completed one vouches for every later frame on the same connection, including `CoreFrame::InstallCore`.

---

## One-shot workload enrollment helper (`enroll-provider/v1`)

- **Invocation:** `kleyad` spawns `/opt/kleya/bin/kleya-enroll-<provider>` with no secret argv or environment variables, writes one UTF-8 JSON line (`EnrollOpenRequest { protocol: "enroll-provider/v1", delivery_key, host_id, nonce, controller, node_endpoint, envelope_b64 }`) to stdin, closes stdin, and reads one UTF-8 JSON line (`EnrollOpenResponse`) from stdout within 30 seconds (`<= 64 KiB`).
- **AWS reference helper (`kleya-enroll-aws`):** Links only `aws-config` (IMDSv2) and `aws-sdk-kms` (`Decrypt`), reconstructs the instance ARN exclusively from local IMDSv2 metadata (`WorkloadIdentity`), verifies `WorkloadIdentity.instance == host_id`, verifies `response.key_id == delivery_key`, and zeroes plaintext buffers before exiting. Run with the single argument `--version` it prints its name and version and exits without reading stdin.

---

## Revocation

Revocation is a decision of the controller. It takes effect on the controller before anything is sent to the Node, and nothing the Node does can delay or undo it.

**Local step.** On `BusRequest::RevokeHost { binding }`, `kleyad` does the following without waiting for the network or for any request already in flight:

1. It stores `state = "revoked"` in its record for the binding and in every other `paired` record under `bindings/` with the same `node_endpoint`. Revocation applies to the machine, not to one handle. If `kleyad` has no record for the binding, it stores the one it was given, as revoked. If its record under the same handle has the same `node_endpoint` but another `nonce`, it revokes that record and returns it. If that record belongs to another machine, it stays, and the revocation is stored beside it.
2. It refuses the endpoint from then on (see [Revoked Nodes](02-transport-and-alpn-router.md#inbound-dial-fairness-and-connection-parking)) and closes every connection to it.
3. It replies `HostRevoked` with the stored binding and the number of connections it closed.

If a record cannot be read or written, `kleyad` still performs step 2 and then replies `io`. The endpoint stays refused until `kleyad` exits, and the caller repeats the request. A `pending` binding is refused with `invalid`, unless `kleyad` holds a `paired` record with the same `nonce`, which it then revokes.

Step 2 closes every kind of session with that peer:

| Session | Effect |
|---|---|
| Capability session this host opened, for `kleya` (`exec`, `harness`, shell, `copy`) or for a capability daemon | Closed. Its bridged streams and unclaimed stream tokens end with it |
| Capability session the peer opened, on any ALPN and under either auth policy | Closed, as above |
| Parked `kleya/core/1` session | Closed and removed from the cache |
| `kleya/core/1` session in use by a request, including an `InstallCapability` or `InstallCore` transfer | Closed. The request fails with `stale`, or with `io` if a binary was not yet completely sent, and the session is not parked. A binary that the Node has already installed stays installed |
| `kleya/core/1` session in which the peer is this host's controller | Closed. The peer may reconnect in that role, because `binding.json` is a separate decision |
| Dial or handshake still in progress | Refused when it asks to be admitted |

**Telling the Node.** `kleyad` then accepts `RemoteCoreRequest` with `CoreFrame::Revoke` for that binding. It refuses the frame with `invalid` for a binding it has not revoked. The notice uses its own `kleya/core/1` connection and the paired reconnect handshake. It accepts only a `mode = "paired"` proof, sends only `Revoke`, gives the peer no role, and is never parked. It is sent whatever build revision the Node announces, because a revoked Node can no longer be updated. `REVOKE_NOTICE_TIMEOUT_SECONDS` (`30 s`) bounds the whole exchange, including the wait for other requests to the same Node and for [a place](02-transport-and-alpn-router.md#inbound-dial-fairness-and-connection-parking). When the Node replies `Ok`, `kleyad` stores `revoke_acknowledged = true`. Any other outcome changes no record, and the request may be repeated. Once `revoke_acknowledged` is set, `kleyad` answers a repeated notice with `Ok` itself and does not contact the Node. It looks at the record again when the wait for other requests ends, so that two notices at once both succeed.

**On the Node.** `CoreFrame::Revoke` stores `state = "revoked"` in `binding.json`, closes every other session with that controller, including other `kleya/core/1` sessions, and tells every capability with the policy `paired-controller-only` ([`ControllerRevoked`](03-capability-bus-ipc.md#control-framing-and-stream-claim-protocol)). `kleya-noded` then ends all [tasks](../../nodes/specs/07-tasks.md) like `kleya task stop`, also one that is just starting, and deletes no output. Another one can only be started after a new pairing. The reply does not wait for that. The Node then replies `Ok` and keeps the connection open until the controller closes it or `CLOSE_DRAIN_TIMEOUT` (`3 s`) passes, so that the reply is not lost. An installation whose binary has already arrived runs to its end, with its rollback; one that is still receiving its binary changes nothing. A Node with a revoked binding neither dials nor answers its controller. If the reply is lost anyway, later notices go unanswered and the controller keeps reporting that the Node did not acknowledge.

**Trust record writes.** `kleyad` reads, checks and writes a trust record under one lock. It never replaces a `revoked` record with another state under the same `nonce`. When a new pairing takes over the handle of a revoked one, which a provider that reuses names can cause, `kleyad` first moves the revoked record to another `<64-hex>.json` name in the same directory, so that the old machine stays refused after a restart. Only a new enrollment replaces the record of another pairing. After a handshake it reads the record again under that lock, and admits the session only if the record is `paired` with the same `nonce`. A controller that holds no record of a Node admits the `paired` binding that the request carried. A `nonce` revoked by the running `kleyad` stays revoked even if its record could not be written. `RevokeHost` holds the same lock from its first read until the sessions are removed, so a handshake that overlaps a revocation is refused. That includes an enrollment of the same machine under a new `nonce` that began before the revocation; it can be started again.

**Pairing again.** A revoked `nonce` is never accepted again by either host. Pairing again needs a new `pending` binding with a new `nonce` on both hosts. For a cloud Node, terminate it and launch another. A manual Node derives its `nonce` from the controller and the handle, so it needs a new handle and a matching new `binding.json`. The endpoint stops being refused when the new record is committed as `paired`.

---

## Assumptions and open questions

**Assumptions**

- Host state directories (`/var/lib/kleya` on Linux Nodes, `~/.config/kleya/daemon` on workstations) reside on local filesystems supporting atomic `rename` and POSIX `0600`/`0700` permissions.
- `bindings/` holds one small record for each Node the operator has enrolled, so `kleyad` can read them all at startup and on every revocation.

**Decisions**

- *Out-of-process `enroll-provider/v1` helper.* **Run cloud workload secret decryption in a tiny standalone helper (`kleya-enroll-aws`) invoked once by `kleyad` on first boot.** Removes all AWS SDK dependencies from `kleyad` while keeping AWS IMDSv2 + KMS decrypt isolated from `kleya-node-aws`'s workstation-only EC2 SDKs.
- *Provider-neutral `HostBinding`.* **Generalize `RemoteBinding` into `HostBinding` carrying `node_kind` (`NodeKind`: `aws-ec2`, `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, `container`) and optional provider coordinates.** Allows bare-metal Linux servers, Mac Studios, and non-AWS cloud VMs to enroll into `kleyad` using identical post-quantum trust semantics.
- *Zero legacy `ProofMode::Upgrade` in `kleya/core/1`.* **Require `node_pqc` and `pairing_key` on every paired `HostBinding` under `kleya/core/1`.** Early-stage development imposes no obligation to preserve bare-`Ed25519` upgrade paths.
- *Handshake bound to its connection.* **Include the TLS exporter value in the signed transcript.** Frames after the handshake are protected by TLS, whose peer identity is `Ed25519` alone. Without the binding, a break of `Ed25519` would let a genuine handshake authorize someone else's frames.
- *Revocation order.* **Store, close, then tell the Node.** The Node being removed may be the one that is compromised, so the controller must not depend on its reply.
- *Repeatable notice.* **Keep `pairing_key` in a revoked record and store `revoke_acknowledged`.** The key lets a later attempt authenticate to the Node, and the flag stops repeats once the Node has answered.
- *Two bus requests.* **`RevokeHost` for the local step, `RemoteCoreRequest` for the notice.** The operator sees the local result at once, and the slow, unreliable part cannot hold it up.
- *Revoked is a stored state, not a deleted record.* **Keep the record.** Deleting it would let the same `nonce` pair again and would lose the key that the notice needs.
- *No automatic retry of the notice.* **The operator repeats the command.** The notice does not affect the safety of the controller, and a background retry would keep dialling a machine the operator has rejected.

**Open questions**

- *Hosts that control each other.* When a host's controller is also one of its Nodes, `kleyad` treats every incoming `kleya/core/1` connection from it as the controller's. Admission is correct, but the reconnect loop of the other host can fail while such a connection waits for a role it does not have. Should the handshake state the dialler's role, or should mutual control be refused at enrollment?
- *Pairing a manual Node again.* No command writes the `pending` `binding.json` of a manual Node. Should `kleyad` gain one?
- *Revoking a controller from the Node.* A Node has no command to revoke its own controller. Is one wanted?

# Change: Replace internal SHA-256 and bare Ed25519 trust anchors with BLAKE3 and post-quantum hybrids

**Status:** Merged · **Merged:** 2026-12-20 · **Date:** 2026-12-17 · **Owner:** Ant Stanley · **Target:** Repo-wide

Replace internal SHA-256 digests and HMAC-SHA-256 proofs in the remote protocol with BLAKE3, remove the direct `ring` dependency in favor of `aws-lc-rs`, and enforce TLS 1.3 with post-quantum hybrid key exchange (`X25519MLKEM768`) on HTTPS release downloads. Upgrade detached session store issuer attestations to `kleya-session-v2` composite `mldsa65-ed25519`, and protect every remote service enrollment and reconnect with an ephemeral `ML-KEM-768` encapsulation, durable `ML-DSA-65` service signatures and a two-tier `BLAKE3` / `BLAKE3-XOF` key schedule.

## Motivation

Three cryptographic surfaces in Kleya relied on internal SHA-256 digests, classical fallback or bare 256-bit elliptic-curve trust anchors:

1. **Remote sessions over iroh (`kleya/remote/2`).** While `iroh 1.7` (`tls-ring-ml-kem`) offers `X25519MLKEM768` with classical fallback during QUIC TLS 1.3 setup, transport authentication relies solely on bare 32-byte `Ed25519` endpoint keys. Once a box reached `paired` state, reconnects checked only `c.remote_id()`, with no post-quantum identity signature and no durable symmetric proof. Manual enrollment (`kleya service fingerprint` and `kleya remote enroll --fingerprint`) hashed only the 32-byte `Ed25519` public key with SHA-256, automatic enrollment proved KMS secret possession with HMAC-SHA-256 and discarded the secret, and machine, job and script payloads used SHA-256 while file copy and self-update already used BLAKE3.
2. **Detached session store attestations (`kleya-session-v1`).** Dedicated secret-store items in macOS Keychain, Windows Credential Manager, 1Password and Azure Key Vault verified issuer pins (`~/.config/kleya/session/<preset>.pub` and `<preset>.sig`) with bare 32-byte `Ed25519` public keys and 64-byte `Ed25519` signatures through `ring`.
3. **HTTPS release client (`rustls`).** `kleya-cli` linked `ring` directly for SHA-256, HMAC-SHA-256, Ed25519 and CSPRNG calls, while `update/release.rs` neither enforced TLS 1.3 (`min_tls_version`, preventing TLS 1.2 negotiation without `X25519MLKEM768`) nor verified that the active `rustls` `CryptoProvider` prioritizes `X25519MLKEM768`.

**Default behavior.** Fresh launches and enrollments establish post-quantum hybrid identity and session keys immediately without new flags or configuration. `ALPN` stays `kleya/remote/2` and the opening revision announcement and `FF 4B 55 01` update prefix remain unchanged, so an existing paired box can still receive `kleya remote update` and upgrades its `RemoteBinding` to post-quantum keys during the post-update confirmation handshake. Detached session store pins move to `kleya-session-v2` (`mldsa65-ed25519`); operators using `<preset>.pub` and `<preset>.sig` re-sign those pins with a composite `ML-DSA-65 + Ed25519` keypair. External protocol formats fixed by third-party tools—OpenSSH `SHA256:` agent key identifiers, EC2 `md5-spki-ed25519` keypair fingerprints, AWS KMS `kleya/enroll/1` encryption-context policy labels, AWS CLI SHA-1 SSO cache filenames, Amazon Linux `sha256sum` launch bootstrap checks and the pre-signed Windows PowerShell bridge package—remain unchanged.

## Affected spec pages

| Page | Change |
|---|---|
| [CLI](../../02-cli-surface.md) | Subcommands (`kleya service fingerprint` and `kleya remote enroll` from [2026-12-14_remote_service.md](2026-12-14_remote_service.md); `kleya update` from [2026-12-16_self_update.md](2026-12-16_self_update.md)) |
| [Testing](../../08-testing.md) | Regression coverage |
| [Credentials and SSO](../../11-credentials-and-sso.md) | Session provider contract (detached issuer signature format) |
| [12-remote-service.md](../../12-remote-service.md) (from the [remote service change](2026-12-14_remote_service.md)) | Enrollment, Job execution |
| [Schema](../../canonical-types.schema.json) | `$defs.RemoteBinding` (from the [remote service change](2026-12-14_remote_service.md)) |

## Proposed changes

### `.specs/02-cli-surface.md` → Subcommands (Modify)

In the service subcommand synopsis and prose introduced by [2026-12-14_remote_service.md](2026-12-14_remote_service.md), replace `kleya remote enroll HANDLE --fingerprint SHA256_HEX` with `kleya remote enroll HANDLE --fingerprint HEX` and update the `kleya service fingerprint` and `kleya remote enroll` descriptions to the composite `BLAKE3` service fingerprint. In `kleya update` step 6 introduced by [2026-12-16_self_update.md](2026-12-16_self_update.md), qualify the HTTPS transport requirement with TLS 1.3 and `X25519MLKEM768`:

> - `kleya service fingerprint` prints the 64-character lowercase hex `BLAKE3` fingerprint derived over the box's existing durable 32-byte `Ed25519` transport public key and durable 1,952-byte `ML-DSA-65` post-quantum public key without starting an endpoint or generating keys.
> - `kleya remote enroll HANDLE --fingerprint HEX` verifies all 64 hex digits of the independently obtained `BLAKE3` service fingerprint against the authenticated peer's composite `Ed25519` and `ML-DSA-65` identity during the post-quantum enrollment handshake.
> - HTTPS release and commit requests in `kleya update` and `kleya remote update` enforce TLS 1.3 minimum and require the `aws-lc-rs` `rustls` provider with `X25519MLKEM768` preferred first.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Post-quantum pairing tests exercise `ML-KEM-768` encapsulation, `ML-DSA-65` transcript signatures and `BLAKE3-XOF` key derivation across automatic secret enrollment, composite `BLAKE3` fingerprint enrollment, interrupted-commit recovery, legacy post-update `RemoteBinding` upgrade and local-daemon session parking. Negative tests confirm rejection of malformed proof key and ciphertext lengths without panicking, and confirm that a peer holding the matching `iroh` `Ed25519` secret key is rejected on reconnect if its `ML-DSA-65` key or `pairing_key` differs.
> - Session store tests verify `kleya-session-v2` composite `mldsa65-ed25519` signatures and confirm independent rejection when either public-key half or either signature half is altered, when a `kleya-session-v1` tuple is signed, or when a 32-byte `Ed25519`-only key is supplied. Release client tests inspect the loopback TLS `ClientHello` to confirm TLS 1.3-only `supported_versions` and an `X25519MLKEM768` key share.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Replace only the dedicated-item signature paragraph (`Dedicated items use the detached issuer signature format...`), keeping all preceding built-in source rules and following `SessionPacket` and helper paragraphs unchanged:

> Dedicated store items in `macos-keychain`, `windows-credential-manager`, `op` and `az` use the [detached issuer signature format](../../../docs/credentials.md#dedicated-session-items) and verify a composite `mldsa65-ed25519` attestation before issuing a `SessionGrant`. `~/.config/kleya/session/<preset>.pub` holds the base64-encoded 1,984-byte raw public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key), and `<preset>.sig` holds the base64-encoded 3,373-byte raw signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) over the compact UTF-8 JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`. Both signature halves must verify; any other key or signature length, or a `kleya-session-v1` attestation, fails with `ConfigInvalid`.
>
> The [Windows bridge](../../../tools/windows-session/README.md) verifies the intended SID, and the CLI continues to verify the pre-signed helper script (`kleya-session.ps1` and `kleya-session.sig`) as a 64-byte `Ed25519` signature against the embedded 32-byte `bridge.pub` key through `aws-lc-rs`.

### `.specs/12-remote-service.md` → Enrollment (Modify)

In `12-remote-service.md → Enrollment` from [2026-12-14_remote_service.md](2026-12-14_remote_service.md), replace the opening keypair paragraph, `Automatic enrollment`, `Explicit fingerprint enrollment` and the first `Commit and reconnect` paragraph with the blocks below. Keep the subsequent `iroh address lookup`, revision announcement, operation-ID replay and heartbeat paragraphs unchanged:

> **Durable service keys.** Generate independent durable `iroh` `Ed25519` keypairs on the controller and box, record a pending `RemoteBinding` with a 64-hex random 32-byte launch nonce and restrict the box to dialing its pinned controller. Alongside `/var/lib/kleya/identity`, the service persists an independent 32-byte `ML-DSA-65` seed in `/var/lib/kleya/pqc_identity` under the same `0600`, single-link, non-symlink and owner-UID checks, refusing silent rotation once pinned. `kleya service fingerprint` derives a 32-byte digest via `blake3::Hasher::new_derive_key("kleya 2026-12-17 service fingerprint v2")` over four-byte big-endian length-prefixed `(ed25519_public_32b, mldsa65_public_1952b)` and prints 64 lowercase hex digits.
>
> **Post-quantum handshake (`Challenge` → `Proof` → `Commit` → `Paired`).** On every fresh control stream after matching revision announcements and `Frame::Hello` (both initial enrollment and paired reconnects), the controller generates a single-use FIPS 203 `ML-KEM-768` decapsulation key (`1,184`-byte encapsulation key) and a 32-byte random challenge. Permit one active challenge per pending binding, bounded by a 60-second monotonic clock starting at issuance, and discard transient secret material on timeout, disconnect, cancellation or rejection.
>
> 1. **Automatic enrollment (`secret`).** While `RemoteBinding.state` is `pending`, the controller generates a fresh 32-byte random secret, seals it via `EnrollmentProvider` and sends `Frame::Challenge` carrying the base64 `ML-KEM-768` encapsulation key, hex KMS envelope and 32-byte challenge. The service opens the envelope, encapsulates a 32-byte `ML-KEM-768` shared secret (`1,088`-byte ciphertext) and builds the `4,398`-byte canonical transcript of four-byte big-endian length-prefixed fields (`"kleya/enroll/2"`, 32-byte launch nonce, controller `EndpointId`, service `EndpointId`, challenge, `ML-KEM-768` encapsulation key, `ML-KEM-768` ciphertext and `1,952`-byte `ML-DSA-65` public key). It signs the transcript with its durable `ML-DSA-65` key (`3,309`-byte signature) and squeezes 96 bytes `(pairing_key, service_proof_key, controller_ack_key)` from `BLAKE3-XOF` initialized with `blake3::Hasher::new_derive_key("kleya 2026-12-17 enroll-secret xof v1")` over `0x01 || kms_secret || mlkem768_ss || blake3::hash(transcript)`. The service replies with `Frame::Proof` carrying the base64 ciphertext, `ML-DSA-65` public key, `ML-DSA-65` signature, `ProofMode` (`pending`, `upgrade` or `paired`) and `blake3::keyed_hash(service_proof_key, transcript)` tag.
> 2. **Explicit fingerprint enrollment (`fingerprint`).** Selecting manual enrollment persists `fingerprint` mode and clears `delivery_key` on the pending controller record before comparison; a box configured for secret delivery accepts a manual commit only from its pinned controller, while a fingerprint launch never accepts an automatic envelope. The controller sends `Frame::Challenge` without an envelope, and the service encapsulates `ML-KEM-768`, signs the `kleya/enroll/2` transcript with `ML-DSA-65`, squeezes `(pairing_key, service_proof_key, controller_ack_key)` via `BLAKE3-XOF` under context `"kleya 2026-12-17 enroll-manual xof v1"` over `0x00 || mlkem768_ss || blake3::hash(transcript)` and sends `Frame::Proof`. The controller validates decoded key and signature byte lengths before transcript construction, verifies the `ML-DSA-65` signature, compares all 64 hex digits of the composite `BLAKE3` service fingerprint against `(peer_ed25519, mldsa65_public)` and verifies the `blake3::keyed_hash` tag in constant time. On mismatch the binding remains pending in `fingerprint` mode.
> 3. **Commit, reconnect and monotone upgrade.** Before sending `Frame::Commit`, the controller atomically persists `RemoteBinding` with `state = "paired"`, `service`, `service_pqc` (64-hex `BLAKE3` digest of the `1,952`-byte `ML-DSA-65` public key) and `pairing_key` (64-hex 32-byte symmetric key), then sends `Frame::Commit` carrying the enrollment method and `blake3::keyed_hash(controller_ack_key, transcript)`. The service verifies the acknowledgement tag in constant time, persists the matching `RemoteBinding` fields and answers `Frame::Paired`. On subsequent reconnects where both ends hold `pairing_key` (`ProofMode::Paired`), both ends verify `service_pqc`, the fresh `ML-DSA-65` transcript signature and mutual `blake3::keyed_hash` tags derived via `BLAKE3-XOF` under context `"kleya 2026-12-17 session-rekey xof v1"` over `0x01 || pairing_key || mlkem768_ss || blake3::hash(transcript)`, without rewriting `RemoteBinding` on disk or consulting `EnrollmentProvider`.
>
> Forging an `iroh` `Ed25519` keypair therefore cannot impersonate either a paired service or a paired controller. If `Frame::Commit` was lost during initial enrollment (leaving the controller `paired` with `service_pqc` pinned while the service remained `pending`), the controller accepts `ProofMode::Pending` under `"kleya 2026-12-17 enroll-manual xof v1"` only when both `service` and `service_pqc` match its pinned record, rotating and committing `pairing_key` across both ends. When a pre-existing paired box with neither `service_pqc` nor `pairing_key` completes its first handshake after `kleya remote update` (`ProofMode::Upgrade`), both ends persist `service_pqc` and `pairing_key` and reject any later `Upgrade` or cleared-key downgrade. Parked connections in the local daemon reload the committed `RemoteBinding`, require `service_pqc` and `pairing_key` on cached leases, and reuse the authenticated QUIC session until idle expiry or disconnect.

### `.specs/12-remote-service.md` → Job execution (Modify)

In the opening paragraph of `12-remote-service.md → Job execution` from [2026-12-14_remote_service.md](2026-12-14_remote_service.md), replace only the SHA-256 payload verification sentence:

> Verify declared lengths and 64-character lowercase hex `BLAKE3` digests (`Payload.blake3`) of machine, job and script payloads before applying them.

### `.specs/canonical-types.schema.json` → `$defs` (Modify)

> `RemoteBinding` gains optional 64-character lowercase hex `service_pqc` and `pairing_key` properties paired via `dependentRequired` and forbidden while `state` is `pending`.

## Type changes

Update `RemoteBinding` (introduced by [2026-12-14_remote_service.md](2026-12-14_remote_service.md)) in `.specs/canonical-types.schema.json` to include the persisted post-quantum service public-key digest (`service_pqc`) and symmetric pairing key (`pairing_key`) on paired and revoked records:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$comment": "Fragment for 2026-12-17-post_quantum_and_blake3. Replaces RemoteBinding in .specs/canonical-types.schema.json on merge.",
  "$defs": {
    "RemoteBinding": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "provider",
        "account",
        "region",
        "instance",
        "nonce",
        "controller",
        "service",
        "enrollment",
        "state"
      ],
      "properties": {
        "provider": { "type": "string", "minLength": 1 },
        "account": { "type": "string", "minLength": 1 },
        "region": { "type": "string", "minLength": 1 },
        "instance": { "type": "string", "minLength": 1 },
        "nonce": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
        "delivery_key": {
          "type": "string",
          "minLength": 1,
          "description": "Public delivery key identifier pinned for AWS pending secret enrollment."
        },
        "controller": { "type": "string", "minLength": 1 },
        "service": { "type": ["string", "null"], "minLength": 1 },
        "service_pqc": {
          "type": "string",
          "pattern": "^[0-9a-f]{64}$",
          "description": "Lowercase hex BLAKE3 digest of the service's durable 1952-byte ML-DSA-65 public key."
        },
        "pairing_key": {
          "type": "string",
          "pattern": "^[0-9a-f]{64}$",
          "description": "Lowercase hex 32-byte post-quantum symmetric pairing secret established via ML-KEM-768 and BLAKE3-XOF."
        },
        "enrollment": { "$ref": "#/$defs/ServiceLaunch/properties/enrollment" },
        "state": { "enum": ["pending", "paired", "revoked"] }
      },
      "dependentRequired": {
        "service_pqc": ["pairing_key"],
        "pairing_key": ["service_pqc"]
      },
      "allOf": [
        {
          "if": {
            "required": ["provider", "state", "enrollment"],
            "properties": {
              "provider": { "const": "aws" },
              "state": { "const": "pending" },
              "enrollment": { "const": "secret" }
            }
          },
          "then": { "required": ["delivery_key"] }
        },
        {
          "if": {
            "required": ["state"],
            "properties": { "state": { "const": "pending" } }
          },
          "then": {
            "properties": { "service": { "type": "null" } },
            "not": {
              "anyOf": [
                { "required": ["service_pqc"] },
                { "required": ["pairing_key"] }
              ]
            }
          },
          "else": {
            "properties": { "service": { "type": "string" } }
          }
        }
      ]
    }
  }
}
```

## Implementation notes

1. `crates/kleya-cli/Cargo.toml` drops `ring` and adds `aws-lc-rs = { version = "1", default-features = false, features = ["alloc", "aws-lc-sys", "prebuilt-nasm"] }` (already resolved at `1.20.0` in `Cargo.lock`, adding zero crates). `crates/kleya-cli/src/update/release.rs` installs `rustls::crypto::aws_lc_rs::default_provider()`, verifies that the active provider offers `X25519MLKEM768` first and sets `.min_tls_version(reqwest::tls::Version::TLS_1_3)` on `reqwest::Client::builder()`.
2. `crates/kleya-cli/src/remote/mod.rs` switches `digest()` to `blake3::hash`. `crates/kleya-cli/src/remote/wire.rs` renames `Payload.sha256` to `Payload.blake3` and updates `Frame::Challenge`, `Frame::Proof` and `Frame::Commit` to carry the `ML-KEM-768` and `ML-DSA-65` fields. `ALPN` stays `kleya/remote/2` because revision checking and `update::begins` precede post-greeting frame parsing.
3. `crates/kleya-cli/src/remote/trust.rs` replaces `ring::rand::SystemRandom` and `ring::hmac` with `aws_lc_rs::rand::SystemRandom`, `PqdsaKeyPair` (`ML_DSA_65_SIGNING`), two-tier `BLAKE3-XOF` key derivation (`Hasher::new_derive_key` + `0x01`/`0x00` secret-presence prefix + `finalize_xof`) and constant-time `blake3::keyed_hash` verification, removes unpinned `Binding::commit` in favor of `Binding::commit_pqc`, and enforces strict `RemoteBinding` JSON Schema parity on `Binding`.
4. `crates/kleya-cli/src/remote/pairing.rs`, `daemon.rs`, `broker.rs`, `operator.rs` and `clap_args.rs` wire the durable `ML-DSA-65` service key, composite `BLAKE3` fingerprint and `ML-KEM-768` handshake across direct CLI sessions, `kleya remote update` probation confirmation and the local connection daemon.
5. `crates/kleya-cli/src/session/stores.rs` and `fixtures.rs` move `<preset>.pub` and `<preset>.sig` verification to `kleya-session-v2` (`mldsa65-ed25519`), retain 64-byte `Ed25519` signature verification against the embedded 32-byte `bridge.pub` key for the Windows PowerShell helper and replace the test-only `ring` SHA-1 call for AWS SSO cache filename generation with `aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY`.

## Merge plan

1. Fold the CLI, testing and session provider modifications into `02-cli-surface.md`, `08-testing.md` and `11-credentials-and-sso.md` (adjusting `../../README.md` and `../../tools/windows-session/README.md` links to `../` inside `11-credentials-and-sso.md`), fold the remote enrollment and payload digest updates into `12-remote-service.md`, bump each modified page's `**Date:**` stamp, and fold `$defs.RemoteBinding` into `canonical-types.schema.json` after [2026-12-14_remote_service.md](2026-12-14_remote_service.md) and [2026-12-16_self_update.md](2026-12-16_self_update.md).
2. Flip `**Status:**` to `Merged` with `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/`, update relative links in this file by prepending `../`, and move its entry in `.specs/README.md` from `### Implemented` to `### Merged`.

## Assumptions and open questions

**Assumptions**

- External protocol formats fixed by third-party systems—OpenSSH `SHA256:` agent key identifiers, EC2 `md5-spki-ed25519` keypair fingerprints, AWS KMS `kleya/enroll/1` encryption-context policy conditions, Amazon Linux `sha256sum` initial launch bootstrap checks and AWS CLI SHA-1 SSO cache filenames—remain governed by those external tools and IAM policies.
- Release servers (`api.github.com`, `objects.githubusercontent.com` and any `KLEYA_UPDATE_API_URL` mirror) support TLS 1.3.

**Decisions**

- *Transport ALPN and in-place updates.* **Retained `kleya/remote/2` and allowed a one-time monotone upgrade of pre-existing paired `RemoteBinding` records.** Renaming the ALPN or rejecting paired records that predate `pairing_key` before `kleya remote update` runs would strand already-running boxes that have no SSH ingress. Once `service_pqc` and `pairing_key` are written on the post-update confirmation handshake, downgrades are rejected.
- *Handshake key schedule.* **Used two-tier `BLAKE3` KDF and `BLAKE3-XOF` with an explicit 1-byte `Option` secret tag over every enrollment and reconnect.** Domain-separated contexts and injective `0x01` / `0x00` secret framing produce independent 256-bit `pairing_key`, `service_proof_key` and `controller_ack_key` outputs bound to the full `4,398`-byte `kleya/enroll/2` transcript.
- *HTTPS release transport.* **Enforced TLS 1.3 minimum and verified `X25519MLKEM768` priority on the `aws-lc-rs` `rustls` provider.** Requiring TLS 1.3 prevents downgrade to TLS 1.2 classical key exchange even when workspace dependencies enable `rustls/tls12`.
- *Windows session bridge signature.* **Retained 64-byte `Ed25519` signature verification against the embedded 32-byte `bridge.pub` key for the PowerShell helper.** The helper script is pre-signed offline by release automation outside the user's secret stores, whereas user-provisioned session store pins (`<preset>.pub` and `<preset>.sig`) upgrade immediately to `kleya-session-v2` `mldsa65-ed25519`.

**Open questions**

- (None at this stage.)

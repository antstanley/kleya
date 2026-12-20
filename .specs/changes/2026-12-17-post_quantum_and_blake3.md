# Change: Replace internal SHA-256 and bare Ed25519 trust anchors with BLAKE3 and post-quantum hybrids

**Status:** Implemented · **Date:** 2026-12-17 · **Owner:** Ant Stanley · **Target:** Repo-wide

Replace internal SHA-256 digests and HMAC-SHA-256 proofs in the remote protocol with BLAKE3, remove the direct `ring` dependency in favor of `aws-lc-rs`, enable post-quantum hybrid TLS 1.3 key exchange (`X25519MLKEM768`) on HTTPS release downloads, upgrade detached session store issuer attestations to `kleya-session-v2` composite `mldsa65-ed25519`, and protect every remote service enrollment and reconnect with an ephemeral `ML-KEM-768` encapsulation, durable `ML-DSA-65` service signatures and a two-tier `BLAKE3` / `BLAKE3-XOF` key schedule.

## Motivation

Three cryptographic surfaces in Kleya relied on internal SHA-256 or bare 256-bit elliptic-curve trust anchors:

1. **Remote sessions over iroh (`kleya/remote/2`).** Transport authentication in `iroh 1.7` uses `Ed25519` endpoint keys and classical elliptic-curve key agreement. Once a box reached `paired` state, reconnects checked only `c.remote_id()`, with no post-quantum key encapsulation and no symmetric proof. Manual enrollment (`kleya service fingerprint` and `kleya remote enroll --fingerprint`) hashed only the 32-byte `Ed25519` public key with SHA-256, automatic enrollment proved KMS secret possession with HMAC-SHA-256 and discarded the secret, and machine, job and script payloads used SHA-256 while file copy and self-update already used BLAKE3.
2. **Detached session store attestations (`kleya-session-v1`).** Dedicated secret-store items in macOS Keychain, Windows Credential Manager, 1Password and Azure Key Vault verified issuer pins (`~/.config/kleya/session/<preset>.pub` and `<preset>.sig`) with bare 32-byte `Ed25519` signatures through `ring`.
3. **HTTPS release client (`rustls`).** `kleya-cli` compiled `rustls` with `aws_lc_rs` and `std` only, omitting `prefer-post-quantum` (`X25519MLKEM768`) while still linking `ring` directly for SHA-256, HMAC-SHA-256, Ed25519 and CSPRNG calls.

**Default behavior.** Fresh launches and enrollments establish post-quantum hybrid identity and session keys immediately without new flags or configuration. `ALPN` stays `kleya/remote/2` and the opening revision announcement and `FF 4B 55 01` update prefix remain unchanged, so an existing paired box can still receive `kleya remote update` and upgrades its `RemoteBinding` to post-quantum keys during the post-update confirmation handshake. Detached session store pins move to `kleya-session-v2` (`mldsa65-ed25519`); operators using `<preset>.pub` and `<preset>.sig` re-sign those pins with a composite `ML-DSA-65 + Ed25519` keypair. External protocol formats fixed by third-party tools—OpenSSH `SHA256:` agent key identifiers, EC2 `md5-spki-ed25519` keypair fingerprints, AWS CLI SHA-1 SSO cache filenames, Amazon Linux `sha256sum` launch bootstrap checks and the pre-signed Windows PowerShell bridge package—remain unchanged.

## Affected spec pages

| Page | Change |
|---|---|
| [CLI](../02-cli-surface.md) | Subcommands (`kleya service fingerprint`, `kleya remote enroll`) |
| [Testing](../08-testing.md) | Regression coverage |
| [Credentials and SSO](../11-credentials-and-sso.md) | Session provider contract (detached issuer signature format) |
| `.specs/12-remote-service.md` (from the [remote service change](2026-12-14_remote_service.md)) | Enrollment, Job execution |
| [Schema](../canonical-types.schema.json) | `$defs.RemoteBinding` (from the [remote service change](2026-12-14_remote_service.md)) |

## Proposed changes

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Update `kleya service fingerprint` and `kleya remote enroll` descriptions from SHA-256 over the `Ed25519` endpoint key to the composite `BLAKE3` service fingerprint:

> - `kleya service fingerprint` prints the 64-character lowercase hex `BLAKE3` fingerprint derived over the box's durable 32-byte `Ed25519` transport public key and durable 1,952-byte `ML-DSA-65` post-quantum public key.
> - `kleya remote enroll <handle> --fingerprint <hex>` verifies all 64 hex digits of the independently obtained `BLAKE3` service fingerprint against the authenticated peer's composite `Ed25519` and `ML-DSA-65` identity during the post-quantum enrollment handshake.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Update dedicated session store issuer attestation verification to `kleya-session-v2` composite `mldsa65-ed25519`:

> Dedicated store items in `macos-keychain`, `windows-credential-manager`, `op` and `az` verify a detached composite `mldsa65-ed25519` signature before issuing a `SessionGrant`. `~/.config/kleya/session/<preset>.pub` holds the base64-encoded 1,984-byte raw public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key). `~/.config/kleya/session/<preset>.sig` holds the base64-encoded 3,373-byte raw signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) over the compact UTF-8 JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`. Both signature halves must verify; a key or signature of any other length, or a `kleya-session-v1` single-algorithm signature, is rejected with `ConfigInvalid`. The embedded `bridge.pub` verification of the pre-signed Windows helper script (`kleya-session.ps1` and `kleya-session.sig`) continues to verify its 32-byte `Ed25519` signature through `aws-lc-rs`.

### `.specs/12-remote-service.md` → Enrollment (Modify)

Replace SHA-256 fingerprints, HMAC-SHA-256 enrollment proofs and bare `Ed25519` reconnect trust with composite `ML-DSA-65` service identity, ephemeral `ML-KEM-768` encapsulation and a two-tier `BLAKE3` / `BLAKE3-XOF` key schedule recorded in `RemoteBinding`:

> **Durable service keys.** Alongside the 32-byte `iroh` `Ed25519` key in `/var/lib/kleya/identity`, the service persists an independent 32-byte `ML-DSA-65` seed in `/var/lib/kleya/pqc_identity` under the same `0600`, single-link, non-symlink and owner-UID checks. `kleya service fingerprint` derives a 32-byte digest with `blake3::derive_key("kleya 2026-12-17 service fingerprint v2", ...)` over length-prefixed `(ed25519_public_32b, mldsa65_public_1952b)` and prints 64 lowercase hex digits.
>
> **Post-quantum handshake (`Challenge` → `Proof` → `Commit` → `Paired`).** On every fresh control stream after matching revision announcements and `Frame::Hello` (both initial enrollment and paired reconnects), the controller generates a single-use FIPS 203 `ML-KEM-768` decapsulation key (`1,184`-byte encapsulation key) and a 32-byte random challenge.
>
> 1. **Automatic enrollment (`secret`).** While `RemoteBinding.state` is `pending`, the controller also generates a 32-byte random secret, seals it via `EnrollmentProvider` and sends `Frame::Challenge` carrying the base64 `ML-KEM-768` encapsulation key, hex KMS envelope and 32-byte challenge. The service opens the KMS envelope, encapsulates a 32-byte `ML-KEM-768` shared secret (`1,088`-byte ciphertext), builds the length-prefixed canonical transcript (`kleya/enroll/2`, launch nonce, controller `EndpointId`, service `EndpointId`, challenge, `ML-KEM-768` encapsulation key, `ML-KEM-768` ciphertext and `1,952`-byte `ML-DSA-65` public key), signs the transcript with its durable `ML-DSA-65` key (`3,309`-byte signature), and squeezes 96 bytes `(pairing_key, service_proof_key, controller_ack_key)` from `BLAKE3-XOF` initialized with `blake3::Hasher::new_derive_key("kleya 2026-12-17 enroll-secret xof v1")` over `kms_secret || mlkem768_ss || blake3::hash(transcript)`. The service replies with `Frame::Proof` containing the ciphertext, `ML-DSA-65` public key, `ML-DSA-65` signature, `ProofMode` (`pending`, `upgrade` or `paired`) and `blake3::keyed_hash(service_proof_key, transcript)` tag.
> 2. **Explicit fingerprint enrollment (`fingerprint`).** The controller sends `Frame::Challenge` without a KMS envelope. The service encapsulates `ML-KEM-768`, signs the `kleya/enroll/2` transcript with `ML-DSA-65`, squeezes `(pairing_key, service_proof_key, controller_ack_key)` via `BLAKE3-XOF` under context `"kleya 2026-12-17 enroll-manual xof v1"` over `mlkem768_ss || blake3::hash(transcript)`, and sends `Frame::Proof`. The controller verifies the `ML-DSA-65` signature, checks all 64 hex digits of the composite `BLAKE3` service fingerprint against `(peer_ed25519, mldsa65_public)` and verifies the `blake3::keyed_hash` tag in constant time.
> 3. **Commit, reconnect and post-update upgrade.** Before sending `Frame::Commit`, the controller atomically persists `RemoteBinding` with `state = "paired"`, `service`, `service_pqc` (64-hex `BLAKE3` digest of the service's `1,952`-byte `ML-DSA-65` public key) and `pairing_key` (64-hex 32-byte symmetric key), then sends `Frame::Commit` carrying the enrollment method and `blake3::keyed_hash(controller_ack_key, transcript)`. The service verifies the controller acknowledgement tag in constant time, persists the matching `RemoteBinding` fields and answers `Frame::Paired`. On every subsequent reconnect where both ends hold `pairing_key`, both ends verify `service_pqc`, the fresh `ML-DSA-65` transcript signature and mutual `blake3::keyed_hash` tags derived via `BLAKE3-XOF` under context `"kleya 2026-12-17 session-rekey xof v1"` over `pairing_key || mlkem768_ss || blake3::hash(transcript)`, without rewriting `RemoteBinding` on disk. Therefore forging an `iroh` `Ed25519` keypair cannot impersonate either a paired service or a paired controller. If `Frame::Commit` was lost during initial enrollment (leaving the controller `paired` with `service_pqc` pinned while the service remained `pending`), or when an earlier paired box with no `pairing_key` completes its first handshake after `kleya remote update`, both ends complete the `ML-KEM-768` + `ML-DSA-65` exchange and persist the resulting `service_pqc` and `pairing_key`; once pinned, neither field may be cleared or downgraded. Parked connections cached in the local connection daemon sync the committed `RemoteBinding` on enrollment and reuse the authenticated QUIC session across CLI invocations until idle expiry or disconnect.

### `.specs/12-remote-service.md` → Job execution (Modify)

Update `Payload` digest verification from SHA-256 to BLAKE3:

> Verify declared lengths and 64-character lowercase hex `BLAKE3` digests (`Payload.blake3`) of machine, job and script payloads before applying them.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Post-quantum pairing tests exercise `ML-KEM-768` encapsulation, `ML-DSA-65` transcript signatures and `BLAKE3-XOF` key derivation across automatic secret enrollment, composite `BLAKE3` fingerprint enrollment, interrupted-commit recovery, legacy post-update `RemoteBinding` upgrade and local-daemon session parking. Negative tests confirm that a peer holding the matching `iroh` `Ed25519` secret key is still rejected on reconnect if its `ML-DSA-65` key or `pairing_key` differs.
> - Session store tests verify `kleya-session-v2` composite `mldsa65-ed25519` signatures and confirm independent rejection when either the `ML-DSA-65` half or the `Ed25519` half is altered, or when a 32-byte `Ed25519`-only key is supplied.

## Type changes

Update `RemoteBinding` (introduced by [2026-12-14_remote_service.md](2026-12-14_remote_service.md)) in `.specs/canonical-types.schema.json` to include the persisted post-quantum service public-key digest (`service_pqc`) and symmetric pairing key (`pairing_key`) on paired and revoked records:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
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
        "enrollment": { "enum": ["secret", "fingerprint"] },
        "state": { "enum": ["pending", "paired", "revoked"] }
      },
      "dependentRequired": {
        "service_pqc": ["pairing_key"],
        "pairing_key": ["service_pqc"]
      },
      "allOf": [
        {
          "if": {
            "properties": {
              "provider": { "const": "aws" },
              "state": { "const": "pending" },
              "enrollment": { "const": "secret" }
            }
          },
          "then": { "required": ["delivery_key"] }
        },
        {
          "if": { "properties": { "state": { "const": "pending" } } },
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

1. `crates/kleya-cli/Cargo.toml` drops `ring`, adds `aws-lc-rs = "1"` (already resolved at `1.20.0` in `Cargo.lock`, adding zero crates to the lockfile) and enables `prefer-post-quantum` on `rustls` so `reqwest` negotiates `X25519MLKEM768` on TLS 1.3 connections.
2. `crates/kleya-cli/src/remote/mod.rs` switches `digest()` to `blake3::hash`. `crates/kleya-cli/src/remote/wire.rs` renames `Payload.sha256` to `Payload.blake3` and updates `Frame::Challenge`, `Frame::Proof` and `Frame::Commit` to carry the `ML-KEM-768` and `ML-DSA-65` fields. `ALPN` stays `kleya/remote/2` because revision checking and `update::begins` precede post-greeting frame parsing.
3. `crates/kleya-cli/src/remote/trust.rs` replaces `ring::rand::SystemRandom` and `ring::hmac` with `aws_lc_rs::rand::SystemRandom`, `PqdsaKeyPair` (`ML_DSA_65_SIGNING`), two-tier `BLAKE3-XOF` key derivation (`Hasher::new_derive_key` + `finalize_xof`) and constant-time `blake3::keyed_hash` verification, and adds `pqc_identity`, `service_fingerprint` and monotone `Binding` post-quantum persistence.
4. `crates/kleya-cli/src/remote/pairing.rs`, `daemon.rs`, `broker.rs`, `operator.rs` and `clap_args.rs` wire the durable `ML-DSA-65` service key, composite `BLAKE3` fingerprint and `ML-KEM-768` handshake across direct CLI sessions, `kleya remote update` probation confirmation and the local connection daemon.
5. `crates/kleya-cli/src/session/stores.rs` and `fixtures.rs` move `<preset>.pub` and `<preset>.sig` verification to `kleya-session-v2` (`mldsa65-ed25519`), retain 32-byte `Ed25519` verification for the embedded `bridge.pub` Windows PowerShell helper and replace the test-only `ring` SHA-1 call for AWS SSO cache filename generation with `aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY`.

## Merge plan

1. Fold the CLI and session provider modifications into `02-cli-surface.md`, `08-testing.md` and `11-credentials-and-sso.md`, and fold the remote enrollment, payload digest and `RemoteBinding` schema updates into `12-remote-service.md` and `canonical-types.schema.json` alongside [2026-12-14_remote_service.md](2026-12-14_remote_service.md).
2. Mark this change spec Merged with its merge date, move it to `changes/merged/` and update relative links.

## Assumptions and open questions

- *Transport ALPN and in-place updates.* **Retained `kleya/remote/2` and allowed a one-time monotone upgrade of pre-existing paired `RemoteBinding` records.** Renaming the ALPN or rejecting paired records that predate `pairing_key` before `kleya remote update` runs would strand already-running boxes that have no SSH ingress. Once `service_pqc` and `pairing_key` are written on the post-update confirmation handshake, downgrades are rejected.
- *External digests and key formats.* **Left third-party protocol formats unchanged.** OpenSSH agent key confirmation (`SHA256:`), EC2 SSH keypair import (`ssh-ed25519` with `md5-spki-ed25519`), Amazon Linux initial launch verification (`sha256sum`, as `b3sum` is not pre-installed on base AL2023 images) and AWS CLI SSO cache filenames (SHA-1) are fixed by external systems rather than Kleya's internal cryptography.
- *Windows session bridge signature.* **Retained 32-byte `Ed25519` verification for the embedded `bridge.pub` PowerShell helper.** The helper script is pre-signed offline by release automation outside the user's secret stores, whereas user-provisioned session store pins (`<preset>.pub` and `<preset>.sig`) upgrade immediately to `kleya-session-v2` `mldsa65-ed25519`.

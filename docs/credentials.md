# Credentials Guide

Kleya keeps **operator session credentials** strictly separate from **cloud compute provisioning credentials**. Authentication and browser login stay outside Kleya (`aws sso login`, `gh auth login`, `gcloud auth login`, `az login`, `op signin`).

Session credentials are authorized interactively in the foreground `kleya` CLI (`kleya space creds sync`), verified against explicit identities and future expiries, sealed with the Space's root key, and delivered into `kleya-spaced` memory (never written into config files, never passed through legacy SSH `SendEnv`, and never derived from compute provisioning profiles).

## Credential presets and allowed environment variables

Every preset enforces a strict allowlist of non-blank, NUL-free environment variables:

| Preset | Allowed environment variables | Notes |
|---|---|---|
| `aws` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | All 3 required; must be temporary STS (`ASIA*`), verified via STS `GetCallerIdentity` in `us-east-1` against `<12-digit-account>/<role>` |
| `github` | `GH_TOKEN` | Verified against GitHub `/user` (or enterprise `/api/v3/user`) and requires an authoritative `GitHub-Authentication-Token-Expiration` header (non-expiring PATs fail) |
| `agent` | Exactly **one** of `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` | Must be backed by a dedicated signed grant or `kleya-auth-agent` plugin |
| `gcp` | `CLOUDSDK_AUTH_ACCESS_TOKEN` | Verified via `https://oauth2.googleapis.com/tokeninfo` (`email_verified == "true"` and expiry) |
| `azure` | `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_CLIENT_SECRET` | All 3 required; `tenant-id/client-id` must match expected `<guid>/<guid>` identity |
| `cloudflare` | `CLOUDFLARE_API_TOKEN` | Identity must be the 32-hex-digit token ID |
| `git` | One or more approved fields from `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL` | Identity is the single loaded `ssh-agent` key's `SHA256:...` fingerprint; built-in grants expire after 15 minutes (900s) |

The serialized combined `SessionPacket` is capped at **48 KiB** (`SESSION_PACKET_MAX`).

## Provider resolution order

When you run `kleya space creds sync <SPACE> --preset <PRESET>`, `kleya` resolves the provider for each preset in this order (no automatic fallback on failure):

1. **`KLEYA_SESSION_PROVIDER`** environment variable (must be an absolute path) — overrides all presets.
2. **Trusted `kleya-auth-<preset>` plugin** installed in `capabilities.bin_dir` (e.g. `kleya-auth-github`, `kleya-auth-agent`).
3. **Explicit binding** in `[credentials]` (`~/.config/kleya/config.toml`) or `SpaceConfig.credential_sources` (per-Space bindings override global `[credentials]`).
4. **Built-in defaults** (only when unbound): `git` → `ssh-agent` (selector `current`), `github` → `gh` (selector `github.com`, requires exactly one keyring-backed account in `hosts.yml` with no inline tokens).

## Configuring `[credentials]` bindings

Bind presets to local providers in `~/.config/kleya/config.toml`. These entries contain **public metadata only** (visible in `kleya config show`) — never put tokens or secrets in config files.

```toml
[credentials]
aws = { provider = "aws-sso", selector = "dev-readonly", identity = "111122223333/Developer" }
github = { provider = "gh", selector = "github.com", identity = "alice" }
gcp = { provider = "gcloud", selector = "alice@example.com", identity = "alice@example.com" }
azure = { provider = "az", selector = "https://dev.vault.azure.net/secrets/sp-grant/0123456789abcdef0123456789abcdef", identity = "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222" }
agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }
cloudflare = { provider = "op", selector = "aaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccc", identity = "0123456789abcdef0123456789abcdef" }
```

### Built-in providers

| Provider | Eligible presets | Selector format | Requirements & verification |
|---|---|---|---|
| `aws-sso` | `aws` | Named AWS SSO profile (`1..=128` label) | Uses `kleya-auth-aws` to read cached IAM Identity Center credentials exclusively from that named profile (ignores `source_profile`, `credential_process`, static keys, env vars) and verifies the assumed role via STS `GetCallerIdentity`. |
| `credsd` | `aws` | Named `creds` entry (`1..=128` label) | Runs `creds get --credential <selector> --format credential-process` (version 1) and verifies the resulting STS session against `<account>/<role>`. |
| `gh` | `github` | GitHub hostname (e.g. `github.com`) | Runs `gh auth token --no-refresh --hostname <host> --user <login>` and verifies login + `GitHub-Authentication-Token-Expiration` via `curl` over HTTPS. |
| `gcloud` | `gcp` | Google account email (must equal `identity`) | Runs `gcloud auth print-access-token <email> --quiet` and introspects via Google `tokeninfo`. |
| `ssh-agent` | `git` | `"current"` | Requires exactly one key in `ssh-add -l -E sha256`, confirms its `SHA256:` fingerprint, reads global `git config user.name` / `user.email`, and asks interactive approval per field. |
| `az` | `azure` | Versioned Azure Key Vault secret URI (`https://<vault>.<cloud-suffix>/secrets/<name>/<32-hex-ver>`) | Verifies the vault suffix matches `az cloud show`, fetches the secret value via `az keyvault secret show`, and verifies the detached `kleya-session-v2` issuer signature. |
| `op` | All except `git` | `<account-id>/<vault-id>/<item-id>` (three 26-char alphanumeric IDs) | Reads field labelled `kleya-<preset>` with biometric unlock disabled; requires an active manual `OP_SESSION` or `OP_SESSION_<account-id>`. Verifies detached `kleya-session-v2` signature. |
| `macos-keychain` | All except `git` | Label (`1..=128` ASCII alnum/`.`/`_`/`-`, starting with alnum) | Reads exact generic password under service `dev.kleya.session.<preset>` and account `<selector>`. Verifies detached `kleya-session-v2` signature. |
| `windows-credential-manager` | All except `git` | Label (`1..=128`, same rule) | Reads generic credential `Kleya/session/<preset>/<selector>` via the signed WSL PowerShell bridge ([WSL setup](../tools/windows-session/README.md)). Verifies detached `kleya-session-v2` signature. |

All external helper subprocesses run with a scrubbed environment (`env_clear()` forwarding only explicit tool paths like `HOME`, `PATH`, `SSH_AUTH_SOCK`, `GH_CONFIG_DIR`, `CLOUDSDK_CONFIG`, `AZURE_CONFIG_DIR`, `WSL_INTEROP`, and — for `op` only — `OP_SESSION*`), a **128 KiB** stdout cap, and a **30-second** timeout.

A preset `mcp-<name>` (1 to 28 characters of `a-z`, `0-9` and `-`, no `-` first) is for the MCP servers of a [Library](library.md#credentials). `op`, `macos-keychain` and `windows-credential-manager` can serve it, or a plugin `kleya-auth-mcp-<name>`. You can bind it in `[credentials]` now, but no command delivers it yet. `kleya space creds` refuses it, and `kleya space init` does not copy it into the configuration of a Space.

## Dedicated session items

The four secret-store providers (`macos-keychain`, `windows-credential-manager`, `op`, and `az`) store a UTF-8 JSON `SessionGrant` object (for Windows Credential Manager, UTF-8 or UTF-16LE up to 2,560 bytes):

```json
{
  "identity": "alice",
  "verified": true,
  "expires": 1893456000,
  "values": {
    "OPENAI_API_KEY": "synthetic-example"
  }
}
```

Store metadata is never trusted on its own. Every dedicated item must be attested by a trusted issuer using a detached post-quantum hybrid signature (`mldsa65-ed25519`):

1. **Pin the issuer's public key** in `~/.config/kleya/session/<preset>.pub` as standard base64 of the **1,984-byte** raw composite public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key).
2. **Install the detached signature** in `~/.config/kleya/session/<preset>.sig` on each rotation as standard base64 of the **3,373-byte** raw composite signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature).
3. **Exact signed message:** Compact UTF-8 JSON with no trailing newline, `values` keys sorted lexicographically, and no ASCII escaping of Unicode:

```json
["kleya-session-v2","agent","macos-keychain","dev-assistant",{"identity":"alice","verified":true,"expires":1893456000,"values":{"OPENAI_API_KEY":"synthetic-example"}}]
```

Both signature halves must verify. Any `kleya-session-v1` signature, bare Ed25519 key/signature, missing file, mismatched binding tuple, or expired timestamp is rejected with exit code `2` (`ConfigInvalid`). Never sign a fabricated expiry for a permanent token.

> **Namespace separation:** Space root key envelopes (`KeyEnvelope`) use a completely separate namespace (`dev.kleya.space.<space>` on macOS Keychain, `~/.config/kleya/spaces/<space>.key` for `file`) and are never enumerated or read by session providers.

## Interactive consent and syncing into Spaces

```bash
# Authorize one or more presets interactively (prompts write to stderr; requires a TTY)
kleya space creds sync work --preset github --preset aws

# Deliver directly to a paired remote Node's kleya-spaced
kleya space creds sync work --preset github --node dev

# Also write a root-signed SealedCredentials packet to S3 (grants/current.sealed)
kleya space creds sync work --preset github --persist-s3

# Execute a command inside the workspace with the active credentials
kleya space exec work --ws main -- gh auth status

# Immediately zeroize cached credentials in kleya-spaced
kleya space creds revoke work
kleya space creds revoke work --node dev
```

This removes the credentials from memory. The host stays a member of the Space, and credentials that it has already used or copied stay valid until they expire at their issuer. To end its membership, run [`kleya space revoke`](spaces.md#removing-a-member).

Declining any prompt (or running without a TTY) exits with code `10` (`UserAborted`).

## Building custom `kleya-auth-<name>` plugins

To integrate a custom credential broker or internal STS, install an executable named `kleya-auth-<preset>` (for example `kleya-auth-agent` or `kleya-auth-aws`) in trusted `capabilities.bin_dir` (owned by you or `root`, non-symlink, not group/world-writable). Alternatively, point `KLEYA_SESSION_PROVIDER` to an absolute executable path to override all presets.

### Two-phase stdio protocol

`kleya` invokes your executable twice with two positional arguments, closed stdin, and expects one JSON object on stdout (<= 128 KiB, 30s timeout, exit `0` on success; nonzero exit denies access):

1. **Phase 1 — `kleya-auth-<preset> describe <preset>`** (runs before prompting the user; must not obtain or emit secrets):
   ```json
   {"identity":"alice","verified":true}
   ```
2. **Phase 2 — `kleya-auth-<preset> issue <preset>`** (runs only after interactive user approval on stderr):
   ```json
   {
     "identity": "alice",
     "verified": true,
     "expires": 1893456000,
     "values": {
       "GH_TOKEN": "ghs_..."
     }
   }
   ```

`kleya` rejects unknown JSON fields, duplicate keys in `values`, unverified grants, identity mismatches between `describe` and `issue`, expired timestamps (`expires <= now`), or variables outside the preset's allowlist — and never echoes raw plugin stdout or error text into diagnostics.

The exit code tells a broken plugin from a refused grant. A reply that is too long or is not the documented JSON record exits `74`. A well-formed reply that is not accepted, for example because the identity changed or the grant has expired, exits `2`.

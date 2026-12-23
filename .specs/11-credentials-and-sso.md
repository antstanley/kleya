# 11 — Credentials and SSO

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya separates interactive operator session grants from cloud compute provisioning credentials. Authentication, browser login, and account selection remain outside Kleya in the operator's external tooling.

## Responsibilities

`kleya` CLI is the sole process permitted to unlock operator native keyrings (`KeyEnvelope` in macOS Keychain, Windows Credential Manager, or 1Password) and prompt for interactive `stderr` consent during session credential issuance. Headless daemons (`kleyad`, `kleya-noded`, `kleya-spaced`) never read operator keychains or ambient cloud provisioning credentials directly; they receive only scoped, expiring, memory-only grants minted by `kleya` over owner-only `0600` Unix sockets or authenticated `kleya/core/1` sessions. Provisioning credentials stay isolated inside the invoked `kleya-node-<provider>` plugin; `kleya` links only the lightweight `kleya-auth-aws` crate (`aws-sso` + STS `GetCallerIdentity`, zero EC2/SSM/IAM/KMS) for operator session grants.

- [Clap](../crates/kleya-cli/src/clap_args.rs) parses `--provider`, `--region`, and `--profile` pass-through inputs.
- [Dispatch](../crates/kleya-cli/src/dispatch.rs) routes session auth through `kleya-cli/src/session/` (`kleya-auth-aws` + built-in adapters + `kleya-auth-<name>` plugins) and forwards cloud provisioning context to `kleya-node-<provider>`.
- Core crates (`kleya-core`, `kleya-net`, `kleya-daemon`, `node-core`, `node-daemon`) link zero cloud SDKs and never receive operator credentials.

## Session provider contract

Built-in adapters share the external provider's two phases, public identity description and authorized issuance. Only external providers use the executable protocol below. Calls receive two arguments, no stdin and one JSON result on stdout. A nonzero status denies access. All providers reject ambiguous sources and keep private diagnostics and values out of public identity fields.

1. `describe PRESET` returns public metadata such as `{"identity":"alice","verified":true}` without obtaining a grant. Use one identifier of 1–256 bytes with ASCII letters, digits or `-_.@:/+=`. AWS uses a 12-digit account number followed by a slash and role. Git uses the single agent key's SHA256 fingerprint.
2. After all confirmations, `issue PRESET` returns the same fields plus `expires` (Unix seconds) and `values` (an object of nonblank strings without NUL). The provider verifies the issued grant belongs to that identity. Kleya rejects a changed identity, unverified or expired grant, unexpected field or unsupported variable. The 48 KiB limit applies to the serialized combined packet before base64 encoding. Provider subprocesses have a separate 128 KiB output limit and a 30-second timeout.

| Preset | Allowed environment |
|---|---|
| git | One or more explicitly selected public fields from `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`. |
| github | `GH_TOKEN` |
| agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` or `OPENAI_API_KEY` |
| aws | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` |
| gcp | `CLOUDSDK_AUTH_ACCESS_TOKEN` |
| azure | `AZURE_CLIENT_ID`, `AZURE_TENANT_ID` and `AZURE_CLIENT_SECRET` |
| cloudflare | `CLOUDFLARE_API_TOKEN` |

**Built-in sources**

| Provider | Eligible preset | Selector and checks |
|---|---|---|
| `ssh-agent` | git | Selector `current` uses the local agent. Require exactly one key and confirm its SHA256 fingerprint. Offer the global Git user name and email as public metadata and require approval for the exact fields mapped to the author and committer variables. Require at least one approved field. No private key or Git config transfer. |
| `gh` | github | The selector is the GitHub hostname and the identity is the expected login. Confirm the authenticated user for the exact grant. Ignore ambient token overrides. Require an explicit binding when the GitHub account index contains inline credentials for the selected host. |
| `aws-sso` | aws | Select one named IAM Identity Center profile and its existing login via `kleya-auth-aws`. Verify the resulting temporary role session against the confirmed account and role via STS `GetCallerIdentity`. |
| `credsd` | aws | Select one named AWS Credential Daemon entry. Use the documented credential-process JSON interface of the local `creds` client. Require version 1, a complete session triple and a future expiration. |
| `gcloud` | gcp | Select the exact Google account. Verify the issued access token belongs to that principal and has a known expiry. |
| `az` | azure | The selector is a versioned Azure Key Vault secret URI and the identity is the tenant ID and client ID joined by a slash. Use two hyphenated GUIDs and a 32-hex-digit vault secret version. Use the signed-in Azure CLI to access only that dedicated expiring service-principal grant. Validate the vault endpoint against the active Azure cloud and verify both IDs. |
| `op` | agent, github, aws, gcp, azure, cloudflare | Select a dedicated 1Password item by the stable IDs of its account, vault and item joined by slashes. Require an existing authorized CLI session. |
| `macos-keychain` | agent, github, aws, gcp, azure, cloudflare | Select one generic password item under the Kleya session service for the current user. |
| `windows-credential-manager` | agent, github, aws, gcp, azure, cloudflare | Select one generic credential under the Kleya session namespace for the interactive Windows user. |

For either native store, the selector is a single ASCII label of 1–128 letters, digits, dots, underscores or hyphens, starting with a letter or digit.

Only `aws-sso` and `credsd` use a profile or daemon entry name as the selector. Store-backed AWS bindings retain their store selectors. All built-in AWS sources require the exact confirmed `account/role`. Verify the returned session with STS `GetCallerIdentity` using only that grant. Reject a different account, role or principal type. Kleya never falls back to provisioning credentials.

Native stores and 1Password accept only dedicated, operator-provisioned session items. The lookup key is scoped by preset and selector. macOS uses service `dev.kleya.session.<preset>` and account equal to the selector. Windows uses target `Kleya/session/<preset>/<selector>` and accepts UTF-8 or UTF-16LE JSON within the 2560-byte blob limit. The signed Windows helper runs locally under the current user's Windows session via WSL. Use a trusted installation path, a private request/response pipe and the same validation as on macOS. Reject unavailable interop, untrusted helpers and mismatched users. Do not enumerate stores, read unrelated application entries, sync caches or change access controls.

Companion Spaces credential attachments managed through `kleya space creds` reuse the same two-phase `describe` and `issue` contract, preset variable allowlists, identity checks, and non-manufactured expiry rules. Space root key envelopes (`KeyEnvelope`) use a separate store namespace from session items: `~/.config/kleya/spaces/<space>.key` (`0600` in a `0700` directory) for `--key-store file` (default), service `dev.kleya.space.<space>` with account `<space_id>` on `macos-keychain` (storing `ML-DSA-65` as its 32-byte FIPS 204 seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)` so the serialized `KeyEnvelope` stays under 400 bytes, well below Windows Credential Manager's 2560-byte blob limit), `op read <key_selector>` for `op`, or `windows-credential-manager` under WSL/Windows. Neither capability enumerates or reads the other's store namespace.

Each dedicated item, including the Azure vault secret, contains the existing `SessionGrant` issue payload for one preset. Match the expected identity and verify its binding to the returned authority independently of the item's `verified` flag. Use authoritative service identity and expiry checks or an issuer-signed attestation bound to the exact grant. Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret.

Dedicated store items in `macos-keychain`, `windows-credential-manager`, `op` and `az` use the detached issuer signature format and verify a composite `mldsa65-ed25519` attestation before issuing a `SessionGrant`. `~/.config/kleya/session/<preset>.pub` holds the base64-encoded 1,984-byte raw public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key), and `<preset>.sig` holds the base64-encoded 3,373-byte raw signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) over the compact UTF-8 JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`. Both signature halves must verify; any other key or signature length, or a `kleya-session-v1` attestation, fails with `ConfigInvalid`.

The [Windows bridge](../tools/windows-session/README.md) verifies the intended SID, and the CLI verifies the pre-signed helper script (`kleya-session.ps1` and `kleya-session.sig`) as a 64-byte `Ed25519` signature against the embedded 32-byte `bridge.pub` key through `aws-lc-rs`.

The [schema](canonical-types.schema.json) names the two successful provider records `SessionIdentity` and `SessionGrant`. `SessionPacket` contains an integer `generation` timestamp, earliest `expires` timestamp, and combined `values` map. Preset-specific keys, identity checks and expiry are enforced in [session.rs](../crates/kleya-cli/src/session.rs). Consent requires terminal input and stderr.

In addition to the built-in session providers (`ssh-agent`, `gh`, `aws-sso` via `kleya-auth-aws`, `credsd`, `gcloud`, `az`, `op`, `macos-keychain`, `windows-credential-manager`), operators may install custom per-provider auth plugins named `kleya-auth-<name>` inside `capabilities.bin_dir` (verified for owner UID, non-group/world-writable mode, and non-symlink path) implementing the identical two-phase `describe PRESET` and `issue PRESET` stdio JSON protocol (`128 KiB` output cap, 30-second timeout). `KLEYA_SESSION_PROVIDER` remains supported as an explicit absolute-path override across all presets. Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons) rather than through legacy SSH `SendEnv` helpers.

## Profile and region resolution

AWS profile, region, STS account verification, and KMS enrollment ARN checks (`KLEYA_AWS_ENROLLMENT_KEY_ARN`, `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) for compute provisioning live exclusively inside `kleya-node-aws` (receiving optional `--region` / `--profile` pass-through context and `[providers.aws]` config from `kleya`), while `kleya-auth-aws` isolates `aws-sso` session grants completely from provisioning profiles. Remote Nodes running `kleya-enroll-aws` use their own workload identity (IMDSv2 + KMS `Decrypt`) and never receive operator credentials.

## Browser-based login

Authentication stays outside Kleya for AWS and all future providers (on 2026-05-19 the operator withdrew `kleya sso login` / `logout` / `status`). `kleya-node-aws` enables native `aws login` (`LoginCredentialsProvider`) and `aws sso login` cached sessions through `aws-config`; `kleya-auth-aws` consumes cached IAM Identity Center sessions via `aws-config`'s `sso` feature. Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code.

## Failure surface

Failed auth or provisioning provider calls surface as [Adapter or PluginFailed](07-error-model.md) (status 70), invalid selectors or mismatched identities as `ConfigInvalid` (2), refused consent as `UserAborted` (10), and helper spawn/timeout/I/O failures, helper output over the 128 KiB limit, and an external provider's reply that is not the expected JSON record as `Io` (74).

## Assumptions and open questions

**Assumptions**

- The selected external auth tool or SDK environment supplies valid cached sessions and permissions for the requested operation.

**Decisions**

- *Credential ownership.* **Enable native session consumption only.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping.
- *Isolate `kleya-auth-aws` from `kleya-node-aws`.* **Link only AWS SSO + STS inside `kleya` while keeping EC2/SSM/IAM/KMS inside `kleya-node-aws`.** Prevents operator CLI installs from pulling in compute provisioning SDKs.

**Open questions**

- (None at this stage.)

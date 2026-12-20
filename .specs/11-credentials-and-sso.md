# 11 — Credentials and SSO

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya consumes AWS credentials through the SDK. Authentication, account selection outside
the process and interactive login belong to the operator's AWS tooling.

## Responsibilities

Remote session access is independent of the SDK chain used by Kleya. The aws preset requires confirmation of the source account and role separately from provisioning. The agent preset requires explicitly supplied operator authorization. GitHub and cloud presets use their own selected identities. Unavailable or expired authorization fails closed. No preset scans keychains or copies credential directories.
Env-only delivery creates no remote credential file. Env-file delivery retains selected values in a login-user-owned file with mode 0600 until replacement or removal. Refresh replaces prior contents and excludes disabled grants. Expiry can precede disconnect. Termination submission does not prove erasure or revoke external grants.

- [Clap](../crates/kleya-cli/src/clap_args.rs) parses provider, region and profile inputs.
- [Dispatch](../crates/kleya-cli/src/dispatch.rs) resolves the provider and region.
- [Client construction](../crates/kleya-aws/src/client.rs) shares a single SDK configuration across EC2 and SSM.
- Core services receive a compute port. They do not receive AWS credential objects.

## Session provider contract

Built-in adapters share the external provider's two phases, public identity description and authorized issuance. Only external providers use the executable protocol below. `KLEYA_SESSION_PROVIDER` selects a trusted executable by absolute path. Calls receive two arguments, no stdin and one JSON result on stdout. A nonzero status denies access. All providers reject ambiguous sources and keep private diagnostics and values out of public identity fields.

1. `describe PRESET` returns public metadata such as `{"identity":"alice","verified":true}` without obtaining a grant. Use one identifier of 1–256 bytes with ASCII letters, digits or `-_.@:/+=`. AWS uses a 12-digit account number followed by a slash and role. Git uses the single agent key's SHA256 fingerprint.
2. After all confirmations, `issue PRESET` returns the same fields plus `expires` (Unix seconds) and `values` (an object of nonblank strings without NUL). The provider verifies the issued grant belongs to that identity. Kleya rejects a changed identity, unverified or expired grant, unexpected field or unsupported variable. The 48 KiB limit applies to the serialized combined packet before base64 encoding. Provider subprocesses have a separate 128 KiB output limit and a 30-second timeout.

| Preset | Allowed environment |
|---|---|
| git | One or more explicitly selected public fields from GIT_AUTHOR_NAME, GIT_AUTHOR_EMAIL, GIT_COMMITTER_NAME, GIT_COMMITTER_EMAIL. Also forwards the verified single-key SSH agent for this attachment. |
| github | GH_TOKEN |
| agent | One explicitly authorized ANTHROPIC_API_KEY, CLAUDE_CODE_OAUTH_TOKEN or OPENAI_API_KEY |
| aws | AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN |
| gcp | CLOUDSDK_AUTH_ACCESS_TOKEN |
| azure | AZURE_CLIENT_ID, AZURE_TENANT_ID and AZURE_CLIENT_SECRET |
| cloudflare | CLOUDFLARE_API_TOKEN |

**Built-in sources**

| Provider | Eligible preset | Selector and checks |
|---|---|---|
| `ssh-agent` | git | Selector `current` uses the local agent. Require exactly one key and confirm its SHA256 fingerprint. Offer the global Git user name and email as public metadata and require approval for the exact fields mapped to the author and committer variables. Require at least one approved field. No private key or Git config transfer. |
| `gh` | github | The selector is the GitHub hostname and the identity is the expected login. Confirm the authenticated user for the exact grant. Ignore ambient token overrides. Require an explicit binding when the GitHub account index contains inline credentials for the selected host. |
| `aws-sso` | aws | Select one named IAM Identity Center profile and its existing login. Verify the resulting temporary role session against the confirmed account and role. |
| `credsd` | aws | Select one named AWS Credential Daemon entry. Use the documented credential-process JSON interface of the local `creds` client. Require version 1, a complete session triple and a future expiration. |
| `gcloud` | gcp | Select the exact Google account. Verify the issued access token belongs to that principal and has a known expiry. |
| `az` | azure | The selector is a versioned Azure Key Vault secret URI and the identity is the tenant ID and client ID joined by a slash. Use two hyphenated GUIDs and a 32-hex-digit vault secret version. Use the signed-in Azure CLI to access only that dedicated expiring service-principal grant. Validate the vault endpoint against the active Azure cloud and verify both IDs. An interactive Azure access token cannot populate the current three-variable Azure contract. |
| `op` | agent, github, aws, gcp, azure, cloudflare | Select a dedicated 1Password item by the stable IDs of its account, vault and item joined by slashes. Require an existing authorized CLI session. |
| `macos-keychain` | agent, github, aws, gcp, azure, cloudflare | Select one generic password item under the Kleya session service for the current user. |
| `windows-credential-manager` | agent, github, aws, gcp, azure, cloudflare | Select one generic credential under the Kleya session namespace for the interactive Windows user. |

For either native store, the selector is a single ASCII label of 1–128 letters, digits, dots, underscores or hyphens, starting with a letter or digit.

Only `aws-sso` and `credsd` use a profile or daemon entry name as the selector. Store-backed AWS bindings retain their store selectors. All built-in AWS sources require the exact confirmed `account/role`. Verify the returned session with STS GetCallerIdentity using only that grant. Reject a different account, role or principal type. The daemon adapter uses the documented credential-process interface independently of preview-only AWS CLI features. See [setup and platform limits](../README.md#choose-session-providers). Kleya never installs the daemon, changes sealed entries, forwards its socket or falls back to provisioning credentials. The SDK can independently use an operator-configured credential process for provisioning.

Native stores and 1Password accept only dedicated, operator-provisioned session items. The lookup key is scoped by preset and selector. macOS uses service `dev.kleya.session.<preset>` and account equal to the selector. Windows uses target `Kleya/session/<preset>/<selector>` and accepts UTF-8 or UTF-16LE JSON within the 2560-byte blob limit. The signed Windows helper runs locally under the current user's Windows session via WSL. Use a trusted installation path, a private request/response pipe and the same validation as on macOS. Reject unavailable interop, untrusted helpers and mismatched users. Do not enumerate stores, read unrelated application entries, sync caches or change access controls.

Each dedicated item, including the Azure vault secret, contains the existing SessionGrant issue payload for one preset. Match the expected identity and verify its binding to the returned authority independently of the item's `verified` flag. Use authoritative service identity and expiry checks or an issuer-signed attestation bound to the exact grant. Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret. For GCP match the confirmed email, for GitHub match the login, for Cloudflare match the 32-hex-digit token ID and for the agent preset match the issuer-verified subject. The agent preset needs explicit authorization for exactly one supported variable. The Cloudflare preset requires a scoped, expiring token. For built-in Git, the local approval covers public fields and a single SSH attachment. Use a 15-minute deadline for starting that attachment. Recheck the fingerprint and deadline after sync. Agent forwarding ends with SSH.

Confirmations, the 48 KiB packet limit, the earliest grant expiry, env-only default and separate env-file consent apply across mixed sources. Kleya does not sign in, refresh remote shells, start a local token cache or expose a command for printing grants.

Dedicated store items in `macos-keychain`, `windows-credential-manager`, `op` and `az` use the [detached issuer signature format](../README.md#dedicated-session-items) and verify a composite `mldsa65-ed25519` attestation before issuing a `SessionGrant`. `~/.config/kleya/session/<preset>.pub` holds the base64-encoded 1,984-byte raw public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key), and `<preset>.sig` holds the base64-encoded 3,373-byte raw signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) over the compact UTF-8 JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`. Both signature halves must verify; any other key or signature length, or a `kleya-session-v1` attestation, fails with `ConfigInvalid`.

The [Windows bridge](../tools/windows-session/README.md) verifies the intended SID, and the CLI continues to verify the pre-signed helper script (`kleya-session.ps1` and `kleya-session.sig`) as a 64-byte `Ed25519` signature against the embedded 32-byte `bridge.pub` key through `aws-lc-rs`.

The [schema](canonical-types.schema.json) names the two successful provider records SessionIdentity and SessionGrant. SessionPacket contains a generation string, earliest expiry, git flag and combined values. The local fingerprint stays outside the packet. Preset-specific keys, identity checks and expiry are enforced in [session.rs](../crates/kleya-cli/src/session.rs).
Consent requires terminal input and stderr. Kleya confirms the destination and any persistence before the capability probe, then confirms each identity and clears old grants before issuance.

The helper accepts the transient packet or a persistent generation identifier over SSH SendEnv. File installation uses stdin and replaces `~/.kleya-session/environment.json` (0600 in a 0700 directory). The helper checks generation and expiry on open. Expiry does not delete the file. A new tmux shell receives values through a private one-shot socket so the tmux server does not inherit the grants. An existing shell retains its prior environment. No background refresh runs.

## Profile and region resolution

| Input | Effect |
|---|---|
| `--provider`, then `KLEYA_PROVIDER`, then file provider | Only `aws` resolves |
| `--region`, then `KLEYA_REGION`, then file default_region | Both clients use this region. The built-in value is `eu-west-1`. |
| Profile | Flag, Kleya environment, AWS environment, file fallback |

Dispatch resolves the profile once. An explicit flag or Kleya environment binding supplies the SDK profile name. Otherwise a nonblank AWS_PROFILE delegates selection to the SDK. Without it, a file profile other than `default` supplies the name.
With no Kleya or file override, blank AWS_PROFILE selects the literal default profile explicitly, while an absent variable leaves SDK discovery unchanged. The process environment remains untouched.
Both clients use the same region and profile decision. SDK credential precedence still applies. An SDK failure propagates without a Kleya retry under another profile.

The explicit client region takes precedence over SDK region discovery.
A Kleya profile flag does not establish which account executes a request.

Local service operations use the same resolved SDK settings as provisioning. During dispatch verify the actual account through STS GetCallerIdentity before accessing service trust records. Never infer it from a profile name. Bind the selected region and account to the exact instance. The service uses its own workload identity for secret delivery and never receives operator credentials.

For new AWS secret launches use operator-supplied `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`. Validate the key region and both accounts. Pin the key ARN as `RemoteBinding.delivery_key` for pending secret enrollment. Pass the profile ARN to the launch adapter as setup configuration. The service reconstructs its ARN from trusted workload metadata. Fingerprint enrollment and paired connections require neither variable, KMS access nor an enrollment role. SSH session presets remain independent.

## Supported credential sources

Kleya uses the SDK credential chain without a custom provider for local AWS provisioning, independently of session provider selection. It relies on SDK inputs such as
environment credentials, shared profiles, cached IAM Identity Center sessions,
credential processes, web identity and instance metadata. The SDK owns source order and refresh.

## Browser-based login

Both the [CLI manifest](../crates/kleya-cli/Cargo.toml) and [AWS manifest](../crates/kleya-aws/Cargo.toml)
enable `credentials-login` on `aws-config` (commit `a35b331b`). The SDK's
`LoginCredentialsProvider` can consume a profile with `login_session` written by
`aws login` directly. No `credential_process` shim is required for that profile.
IAM Identity Center users run `aws sso login` externally and the SDK consumes the cached session.

On 2026-05-19 the operator withdrew the proposal for `kleya sso login`, `logout` and
`status`. Authentication stays outside Kleya for AWS and future providers. Kleya does
not initiate device authorization, open a browser, manage its own token cache or
expose a login-specific error or exit code. This decision allows SDK session refresh.
Local SSH private keys are independent of AWS authentication.

## Failure surface

There is no separate account probe before dispatch. A failed SDK request can surface as
[Adapter](07-error-model.md) with status 70. Failure text depends on the provider cause.
Even a dry-run can require an authenticated SSM alias lookup.
The shared SDK loader does not apply the retry constants (five attempts, 200 ms base and 5,000 ms cap) or the 30-second AWS_CALL_TIMEOUT_SECONDS constant in [core limits](../crates/kleya-core/src/limits.rs). SDK configuration governs request timing.

## Assumptions and open questions

**Assumptions**

- The selected SDK environment supplies credentials and permissions for the requested operation.

**Decisions**

- *Credential ownership.* **Enable native session consumption only.** The SDK handles credentials while operators choose their login tool.
- *Region.* **Documented the explicit client value.** This identifies the region used for resource operations.

**Open questions**

- (None at this stage.)

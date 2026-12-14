# 11 — Credentials and SSO

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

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

`KLEYA_SESSION_PROVIDER` selects an operator-supplied executable by absolute path. It is the trust boundary for source identity and expiry. It must reject ambiguous or unauthorized sources. It must never return a secret in the public identity. Each call receives two arguments, reads no stdin, emits one JSON object on stdout and exits zero on success. Kleya discards provider diagnostics. A nonzero status denies the request.

1. `describe PRESET` returns public metadata such as `{"identity":"alice","verified":true}` without obtaining a grant. Use one identifier of 1–256 bytes with ASCII letters, digits or `-_.@:/+=`. AWS uses a 12-digit account number followed by a slash and role. Git uses the single agent key's SHA256 fingerprint.
2. After all confirmations, `issue PRESET` returns the same fields plus `expires` (Unix seconds) and `values` (an object of nonblank strings without NUL). The provider verifies the issued grant belongs to that identity. Kleya rejects a changed identity, unverified or expired grant, unexpected field or unsupported variable. The 48 KiB limit applies to the serialized combined packet before base64 encoding. It does not bound the provider subprocess output.

| Preset | Allowed environment |
|---|---|
| git | One or more explicitly selected public fields from GIT_AUTHOR_NAME, GIT_AUTHOR_EMAIL, GIT_COMMITTER_NAME, GIT_COMMITTER_EMAIL. Also forwards the verified single-key SSH agent for this attachment. |
| github | GH_TOKEN |
| agent | One explicitly authorized ANTHROPIC_API_KEY, CLAUDE_CODE_OAUTH_TOKEN or OPENAI_API_KEY |
| aws | AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN |
| gcp | CLOUDSDK_AUTH_ACCESS_TOKEN |
| azure | AZURE_CLIENT_ID, AZURE_TENANT_ID and AZURE_CLIENT_SECRET |
| cloudflare | CLOUDFLARE_API_TOKEN |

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

## Supported credential sources

The application supplies no custom credential provider for AWS provisioning. It relies on SDK inputs such as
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

- None.

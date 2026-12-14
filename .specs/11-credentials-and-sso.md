# 11 — Credentials and SSO

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya consumes AWS credentials through the SDK. Authentication, account selection outside
the process and interactive login belong to the operator's AWS tooling.

## Responsibilities

- [Clap](../crates/kleya-cli/src/clap_args.rs) parses provider, region and profile inputs.
- [Dispatch](../crates/kleya-cli/src/dispatch.rs) resolves the provider and region.
- [Client construction](../crates/kleya-aws/src/client.rs) shares a single SDK configuration across EC2 and SSM.
- Core services receive a compute port. They do not receive AWS credential objects.

## Profile and region resolution

| Input | Effect |
|---|---|
| `--provider`, then `KLEYA_PROVIDER`, then file provider | Only `aws` resolves |
| `--region`, then `KLEYA_REGION`, then file default_region | Both clients use this region. The built-in value is `eu-west-1`. |
| Profile | Flag, Kleya environment, AWS environment, file fallback |

Dispatch resolves the profile once. An explicit flag or Kleya environment binding supplies the SDK profile name. Otherwise a nonblank AWS_PROFILE delegates selection to the SDK. Without it, a file profile other than `default` supplies the name.
With no Kleya or file override, blank AWS_PROFILE selects the literal default profile explicitly, while an absent variable leaves SDK discovery unchanged. The process environment remains untouched.
Both clients use the same region and profile decision. The process environment is unchanged. SDK credential precedence still applies. An SDK failure propagates without a Kleya retry under another profile.

The explicit client region takes precedence over SDK region discovery.
A Kleya profile flag does not establish which account executes a request.

## Supported credential sources

The application supplies no custom credential provider. It relies on SDK inputs such as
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
The SDK loaders do not apply the retry constants or the 30-second AWS_CALL_TIMEOUT_SECONDS constant in [core limits](../crates/kleya-core/src/limits.rs). SDK configuration governs request timing.

## Assumptions and open questions

**Assumptions**

- The selected SDK environment supplies credentials and permissions for the requested operation.

**Decisions**

- *Credential ownership.* **Enable native session consumption only.** The SDK handles credentials while operators choose their login tool.
- *Region.* **Documented the explicit client value.** This identifies the region used for resource operations.

**Open questions**

- None.

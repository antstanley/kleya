# Change — Built-in providers for opt-in session credentials

**Status:** Merged · **Merged:** 2026-12-14 · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Target:** Repo-wide

Let operators use the seven existing SSH credential presets without writing a provider executable. Add AWS Credential Daemon, IAM Identity Center, GitHub CLI, SSH agent, Google Cloud CLI, Azure CLI, 1Password CLI, macOS Keychain and Windows Credential Manager integrations. Preserve the existing external provider protocol.

## Motivation

[Session credentials](2026-05-21-credential-forwarding.md) currently require a custom executable even when a local tool can supply a verified grant. The operator has to implement identity selection, expiry handling and error redaction.

A source used to provision a box may have much broader permissions than a session needs. Keep the two selections independent. Installing a tool or registering a source must never enable a preset.

## Affected spec pages

| Canonical page | Sections |
|---|---|
| [00-overview.md](../../00-overview.md) | Non-goals, Scope summary |
| [02-cli-surface.md](../../02-cli-surface.md) | `kleya connect`, `kleya launch` |
| [03-configuration.md](../../03-configuration.md) | Canonical schema, Built-in defaults, Precedence |
| [06-launch-and-connect.md](../../06-launch-and-connect.md) | `ConnectService::plan` orchestration |
| [07-error-model.md](../../07-error-model.md) | Exit-code mapping |
| [08-testing.md](../../08-testing.md) | Regression coverage |
| [11-credentials-and-sso.md](../../11-credentials-and-sso.md) | Session provider contract, Supported credential sources |
| [architecture-principles.md](../../architecture-principles.md) | Assumptions and open questions |
| [canonical-types.schema.json](../../canonical-types.schema.json) | SshCfg, SessionSources, SessionSource |

## Proposed changes

### `.specs/00-overview.md` → Non-goals (Modify)

Replace the Windows bullet.

> Native Windows execution of the main CLI remains outside scope. The Linux CLI under WSL can use a separately packaged Windows Credential Manager helper.

### `.specs/00-overview.md` → Scope summary (Modify)

Replace the Platforms row.

> | Platforms | Unix CLI on Linux and macOS, x86_64 and aarch64 | Windows support is confined to the native credential helper invoked through WSL interoperability. SSH and process replacement stay on Unix. |

### `.specs/architecture-principles.md` → Assumptions and open questions (Modify)

Replace the Unix-only assumption.

> The main CLI requires Linux or macOS for process replacement on connect. Only the Credential Manager helper runs natively on Windows, invoked from Linux under WSL.

### `.specs/02-cli-surface.md` → `kleya connect` (Add)

> Help points to `[ssh.credential_sources]` for source selection and explains the optional external override. For example, `kleya connect box --creds aws,github --print` previews the two names and delivery mode without revealing source selectors, identities or store entries. Interactive confirmation identifies the destination, preset, provider and intended public identity on stderr.

### `.specs/02-cli-surface.md` → `kleya launch` (Add)

> `launch --connect` uses the same source resolution and confirmations as connect. Before provisioning, validate the merged selection, the syntax of any active external override and the presence of a binding or documented default for each active preset without an override. Installed tools and live identities are checked only during attachment. A later authorization failure leaves the launched instance running and the printed instance handle available for recovery. A dry run or a launch without attachment never consults a session provider.

### `.specs/03-configuration.md` → Canonical schema (Add)

> The optional `[ssh.credential_sources]` table is a SessionSources map from preset names to SessionSource records. A binding alone never enables a preset. Each record names a provider, a non-secret selector and the expected public identity. Values are literal, with no shell or environment expansion. Unknown fields, blank or control-bearing strings, duplicate keys, incompatible preset/provider pairs and invalid identities are rejected. The same rules apply across TOML, YAML, JSON and JSONC. No secret, executable command or inline grant belongs in this table. `config show` round-trips these public settings without provider access.
>
> ```toml
> [ssh.credential_sources]
> aws = { provider = "credsd", selector = "dev-readonly", identity = "111122223333/Developer" }
> github = { provider = "gh", selector = "github.com", identity = "alice" }
> agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }
> cloudflare = { provider = "windows-credential-manager", selector = "dev-dns", identity = "0123456789abcdef0123456789abcdef" }
> ```

### `.specs/03-configuration.md` → Built-in defaults (Add)

> SessionSources defaults to an empty map. Unbound `git` uses the single-key SSH agent and unbound `github` uses GitHub CLI for github.com when exactly one eligible identity exists. Each still requires explicit preset activation and confirmation. Other presets require a binding or the external override. No account is inferred from the provisioning profile.

### `.specs/03-configuration.md` → Precedence (Add)

> Resolve enabled presets after applying the existing opt-ins and opt-outs. A set `KLEYA_SESSION_PROVIDER` overrides every enabled preset using the existing absolute-path contract. An empty or relative override fails for active execution. Preview validates syntax and preset combinations but needs no provider binding, installed tool or authorization. Otherwise use the explicit per-preset binding, then its documented default only when the binding is absent. Validate source availability only for active presets during execution. Never retry a failed provider under a different source or identity. An attaching execution with no presets performs cleanup without selecting a source.

### `.specs/06-launch-and-connect.md` → `ConnectService::plan` orchestration (Add)

> Planning validates static choices without discovering accounts, invoking helpers, prompting for store access or acquiring session grants. On execution, confirm the managed destination and any persistent delivery, then check remote capability. Present each intended identity using public metadata only. When discovery would require secret access, require an explicit identity before proceeding. Obtain every confirmation before clearing prior grants and requesting replacements. Verify each issued identity and expiry before delivering any values. A mismatch, cancellation or partial failure discards the entire new set and prevents sync and attachment. Existing cleanup, post-sync checks and session lifetime rules apply to every provider.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Replace only the opening paragraph. Keep the numbered external protocol steps, variable allowlist and all following paragraphs on packet structure, consent and delivery. Insert the built-in source rules after the allowlist.

> Built-in adapters share the external provider's two phases, public identity description and authorized issuance. Only external providers use the executable protocol below. `KLEYA_SESSION_PROVIDER` selects a trusted executable by absolute path. Calls receive two arguments, no stdin and one JSON result on stdout. A nonzero status denies access. All providers reject ambiguous sources and keep private diagnostics and values out of public identity fields.

> **Built-in sources**
>
> | Provider | Eligible preset | Selector and checks |
> |---|---|---|
> | `ssh-agent` | git | Selector `current` uses the local agent. Require exactly one key and confirm its SHA256 fingerprint. Offer the global Git user name and email as public metadata and require approval for the exact fields mapped to the author and committer variables. Require at least one approved field. No private key or Git config transfer. |
> | `gh` | github | The selector is the GitHub hostname and the identity is the expected login. Confirm the authenticated user for the exact grant. Ignore ambient token overrides. |
> | `aws-sso` | aws | Select one named IAM Identity Center profile and its existing login. Verify the resulting temporary role session against the confirmed account and role. |
> | `credsd` | aws | Select one named AWS Credential Daemon entry. Use the documented credential-process JSON interface of the local `creds` client. Require version 1, a complete session triple and a future expiration. |
> | `gcloud` | gcp | Select the exact Google account. Verify the issued access token belongs to that principal and has a known expiry. |
> | `az` | azure | The selector is a versioned Azure Key Vault secret URI and the identity is the tenant ID and client ID joined by a slash. Use the signed-in Azure CLI to access only that dedicated expiring service-principal grant. Validate the vault endpoint against the active Azure cloud and verify both IDs. An interactive Azure access token cannot populate the current three-variable Azure contract. |
> | `op` | agent, github, aws, gcp, azure, cloudflare | Select a dedicated 1Password item by the stable IDs of its account, vault and item joined by slashes. Require an existing authorized CLI session. |
> | `macos-keychain` | agent, github, aws, gcp, azure, cloudflare | Select one generic password item under the Kleya session service for the current user. |
> | `windows-credential-manager` | agent, github, aws, gcp, azure, cloudflare | Select one generic credential under the Kleya session namespace for the interactive Windows user. |
>
> For either native store, the selector is a single ASCII label of 1–128 letters, digits, dots, underscores or hyphens, starting with a letter or digit.
>
> Only `aws-sso` and `credsd` use a profile or daemon entry name as the selector. Store-backed AWS bindings retain their store selectors. All built-in AWS sources require the exact confirmed `account/role`. Verify the returned session with STS GetCallerIdentity using only that grant. Reject a different account, role or principal type. The daemon adapter uses the documented credential-process interface independently of preview-only AWS CLI features. Document the current preview status and platform limits with the installation link. Kleya never installs the daemon, changes sealed entries, forwards its socket or falls back to provisioning credentials. The SDK can independently use an operator-configured credential process for provisioning.
>
> Native stores and 1Password accept only dedicated, operator-provisioned session items. The lookup key is scoped by preset and selector. macOS uses service `dev.kleya.session.<preset>` and account equal to the selector. Windows uses target `Kleya/session/<preset>/<selector>`. The signed Windows helper runs locally under the current user's Windows session via WSL. Use a trusted installation path, a private request/response pipe and the same validation as on macOS. Reject unavailable interop, untrusted helpers and mismatched users. Do not enumerate stores, read unrelated application entries, sync caches or change access controls.
>
> Each dedicated item, including the Azure vault secret, contains the existing SessionGrant issue payload for one preset. Match the expected identity and verify its binding to the returned authority independently of the item's `verified` flag. Use authoritative service identity and expiry checks or an issuer-signed attestation bound to the exact grant. Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret. For GCP match the confirmed email, for GitHub match the login, for Cloudflare match the token ID and for the agent preset match the issuer-verified subject. The agent preset needs explicit authorization for exactly one supported variable. The Cloudflare preset requires a scoped, expiring token. For built-in Git, the local approval covers public fields and a single SSH attachment. Use a 15-minute deadline for starting that attachment. Recheck the fingerprint and deadline after sync. Agent forwarding ends with SSH.
>
> Confirmations, the 48 KiB packet limit, the earliest grant expiry, env-only default and separate env-file consent apply across mixed sources. Kleya does not sign in, refresh remote shells, start a local token cache or expose a command for printing grants.

### `.specs/11-credentials-and-sso.md` → Supported credential sources (Modify)

Replace the first sentence only.

> Kleya uses the SDK credential chain without a custom provider for local AWS provisioning, independently of session provider selection.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> Invalid source configuration, unsupported platform, missing authorization, expired grants and identity mismatches return ConfigInvalid (2). Refused or unavailable interactive consent, including cancellation of a native consent dialog, returns UserAborted (10). Helper launch, timeout, store transport and cleanup I/O failures return Io (74). Diagnostics name the preset, provider and corrective action. They omit raw tool output, store contents, private locators and credential values.

### `.specs/08-testing.md` → Regression coverage (Add)

> Exercise each provider with synthetic identities and expiring grants through connect and chained launch. Assert zero session-provider calls for preview, disabled selections, dry-run and unsupported destinations. Cover explicit override priority, missing bindings, account switches, untrusted output, refusal, expiration during sync, failed replacement, opt-out cleanup, redaction and no fallback. Native integration tests use disposable, namespaced entries on macOS and Windows through WSL. Record platform results separately from mock conformance.

## Type changes

### `.specs/canonical-types.schema.json` → `$defs` (Modify)

The populated SshCfg adds only `credential_sources`. Source omission supplies an empty SessionSources map. Validate the provider matrix, provider-specific selector grammar and identity rules in core. Detect duplicate keys while parsing each format, before conversion to a map can discard them. The external wire format stays unchanged.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "SshCfg": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "user",
        "tmux",
        "tmux_session",
        "term",
        "extra_args",
        "forward",
        "credentials",
        "credential_sources"
      ],
      "properties": {
        "user": {
          "type": "string"
        },
        "tmux": {
          "type": "boolean"
        },
        "tmux_session": {
          "type": "string",
          "description": "The CLI session override has a separate pattern check."
        },
        "term": {
          "type": "string",
          "description": "TERM sent to the remote pty via `ssh -o SetEnv`; empty string forwards the local $TERM."
        },
        "extra_args": {
          "type": "array",
          "items": {
            "type": "string"
          }
        },
        "forward": {
          "$ref": "#/$defs/SshForwardCfg"
        },
        "credentials": {
          "$ref": "#/$defs/SshCredentialsCfg"
        },
        "credential_sources": {
          "$ref": "#/$defs/SessionSources"
        }
      }
    },
    "SessionSources": {
      "type": "object",
      "default": {},
      "propertyNames": {
        "enum": [
          "git",
          "github",
          "agent",
          "aws",
          "gcp",
          "azure",
          "cloudflare"
        ]
      },
      "additionalProperties": {
        "$ref": "#/$defs/SessionSource"
      }
    },
    "SessionSource": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "provider",
        "selector",
        "identity"
      ],
      "properties": {
        "provider": {
          "enum": [
            "ssh-agent",
            "gh",
            "aws-sso",
            "credsd",
            "gcloud",
            "az",
            "op",
            "macos-keychain",
            "windows-credential-manager"
          ]
        },
        "selector": {
          "type": "string",
          "pattern": "\\S",
          "not": { "pattern": "[\\u0000-\\u001f\\u007f-\\u009f]" }
        },
        "identity": {
          "type": "string",
          "pattern": "^[A-Za-z0-9_.@:/+=-]+$",
          "minLength": 1,
          "maxLength": 256
        }
      }
    }
  }
}
```

## Implementation notes

1. Extend `crates/kleya-core/src/config.rs:99` and `crates/kleya-core/src/credentials.rs:28`. Keep selectors separate from the copyable preset flags. Validate before launch through `crates/kleya-cli/src/attachment.rs:75` and `crates/kleya-cli/src/dispatch.rs:131`. Preserve preview output at `attachment.rs:102`. Check duplicate keys before the JSONC value conversion at `crates/kleya-cli/src/config_loader.rs:39`.
2. Extract the provider interface at `crates/kleya-cli/src/session.rs:122`. Route description and issuance at `session.rs:177` through one provider decision per preset. Preserve authorization order at `session.rs:301`. Keep tool and OS calls in adapters and AWS identity checks in kleya-aws. Bound subprocess duration and output, suppress raw diagnostics and cancel children on failure.
3. Use the [AWS installation guide](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-credsd-install.html) and [credential-process contract](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-credsd-credential-process.html). Gate support on the installed client and service capabilities. Test stopped daemon, expired sign-in, malformed output, profile isolation and wrong STS principal using offline fixtures.
4. Follow [Apple Keychain Services](https://developer.apple.com/documentation/security/ksecclassgenericpassword) and [Windows Credential Manager](https://learn.microsoft.com/en-us/windows/win32/api/wincred/ns-wincred-credentialw). Package and sign the Windows bridge separately. Test locked, missing, denied, duplicate and wrong-user items. Assert exact lookup counts and no enumeration. Keep existing Unix CLI release targets.
5. Document setup and migration in README, generated help and the distributed skill. Include an external-provider compatibility fixture, both delivery modes and a mixed-source session. Run workspace formatting, Clippy, Nextest, dependency and coverage gates before merge.

## Merge plan

1. After implementation and verification, apply each block to the named heading and update affected page dates. Preserve the external protocol, allowlist and provisioning precedence.
2. Merge the three definitions into the canonical schema. Validate populated records against the combined schema. Exercise defaults, duplicate keys, all four source formats, provider compatibility and selector grammar through the parser and core validator.
3. Check platform packaging and test evidence, run spec-reviewer against the resulting branch and verify local links.
4. Mark this proposal Merged with the merge date, move it to `changes/merged/`, repair relative links and move its [index entry](../../README.md#change-specs) from pending to history.

## Assumptions and open questions

**Assumptions**

- Operators provision dedicated sources and authenticate locally outside Kleya. A local tool may lack an eligible expiring grant.

**Decisions**

- *Compatibility.* **Kept the external override authoritative.** Existing installations retain their configured trust boundary.
- *AWS.* **Separated daemon entries from SDK profile selection.** Provisioning privileges do not establish the intended remote role.
- *Native storage.* **Used exact, application-owned entries.** Selecting a preset grants no permission to search unrelated credentials.
- *Windows.* **Chose a WSL bridge.** It provides native store access while preserving Unix SSH execution.

**Open questions**

- (None at this stage.)

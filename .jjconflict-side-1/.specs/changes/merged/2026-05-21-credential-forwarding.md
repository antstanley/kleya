# Change — Opt-in session credentials

**Status:** Merged · **Merged:** 2026-12-14 · **Date:** 2026-05-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Revised 2026-12-14. Add explicit credential presets to interactive attachment. No preset is enabled by default.

## Motivation

Operators need to distinguish local provisioning authority from access granted to a remote session.
A plan must reveal what is requested without accessing credentials or changing the destination.
The [forwarding proposal](2026-05-21-ssh-port-forwarding.md) shares SshCfg but is independent.

## Affected spec pages

| Canonical page | Sections |
|---|---|
| [02-cli-surface.md](../../02-cli-surface.md) | `kleya connect`, `kleya launch` |
| [03-configuration.md](../../03-configuration.md) | Canonical schema, Built-in defaults |
| [06-launch-and-connect.md](../../06-launch-and-connect.md) | `ConnectService::plan` orchestration, Argv assembly |
| [05-bootstrap-rendering.md](../../05-bootstrap-rendering.md) | Template variables, Template body |
| [11-credentials-and-sso.md](../../11-credentials-and-sso.md) | Responsibilities |
| [07-error-model.md](../../07-error-model.md) | Exit-code mapping |
| [canonical-types.schema.json](../../canonical-types.schema.json) | SshCfg and SshCredentialsCfg |

## Proposed changes

### `.specs/02-cli-surface.md` → `kleya connect` (Add)

> Repeatable `--creds` and `--no-creds` accept comma-separated preset names. A name in both lists, an empty element or an unknown name fails with ConfigInvalid before remote work. Repetition within one list is idempotent. Explicit choices override configuration.
> With `--print`, stdout remains one shell-quoted SSH command. A separate stderr summary names the selected presets and delivery policy only. Preview performs ordinary instance and key resolution without credential lookup, forwarding, staging, cleanup or session execution.

### `.specs/02-cli-surface.md` → `kleya launch` (Add)

> Launch accepts the same credential flags only with `--connect`. Explicit credential flags with dry-run or without attachment fail before provisioning. Configured presets have no effect on non-attaching launches. Launch has no print flag.

### `.specs/03-configuration.md` → Canonical schema (Add)

> The top-level SshCfg contains an optional source block `[ssh.credentials]`. Its populated SshCredentialsCfg has boolean fields git, github, agent, aws, gcp, azure and cloudflare plus delivery. Strict parsing rejects unknown fields. Template entries do not override session policy.

### `.specs/03-configuration.md` → Built-in defaults (Add)

> All seven presets default to false. Delivery defaults to env-only. Persisting values requires an explicit env-file choice in configuration and consent for the selected destination. An empty block grants no access. For env-file, confirm persistent delivery separately for each destination and invocation. Refusal or unavailable interactive input aborts before preparation.

### `.specs/06-launch-and-connect.md` → `ConnectService::plan` orchestration (Add)

> The plan records selected names and delivery policy only. For execution with a preset selected, resolve a managed target, confirm the destination and display the intended source identity without secrets. Reject an unverified identity, unsupported capability or ambiguous source before granting access. The print branch returns before execution.
> After readiness, before any requested directory sync or attachment, reconcile the requested set with any prior Kleya-managed session state. Disablement, including an empty selection, removes stale grants on supported boxes. Abort on cleanup or preparation failure. Report incomplete cleanup without values. Existing shells can retain earlier values. Reattachment does not refresh those shells.

### `.specs/06-launch-and-connect.md` → Argv assembly (Add)

> The git preset permits agent access only for the selected SSH session and copies only explicitly selected public identity fields. It never copies a complete configuration file. The github preset governs GitHub CLI access separately. Reject conflicting raw forwarding options for managed presets. Keep secret values out of argv, previews, tracing and errors.

### `.specs/05-bootstrap-rendering.md` → Template variables (Add)

> BootstrapVars includes the boolean enable_credential_forwarding, false by default. New embedded templates enable support only when configured during creation. No credential value enters rendered user-data.

### `.specs/05-bootstrap-rendering.md` → Template body (Add)

> Enabled images provide session setup, capability detection and cleanup for the login user. Existing templates and opaque overrides receive no automatic modification. A requested mode without matching support fails before credential access and reports the missing capability. No silent switch to persistent delivery occurs.

### `.specs/11-credentials-and-sso.md` → Responsibilities (Add)

> Remote session access is independent of the SDK chain used by Kleya. The aws preset requires confirmation of the source account and role separately from provisioning. The agent preset requires explicitly supplied operator authorization. GitHub and cloud presets use their own selected identities. Unavailable or expired authorization fails closed. No preset scans keychains or copies credential directories.
> Env-only delivery creates no remote credential file. Env-file delivery retains selected values in a login-user-owned file with mode 0600 until replacement or removal. Refresh replaces prior contents and excludes disabled grants. Expiry can precede disconnect. Termination submission does not prove erasure or revoke external grants.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> Invalid selection and unsupported delivery use ConfigInvalid (2). Refused or unavailable consent returns UserAborted (10). Credential preparation or cleanup I/O failures use Io (74) with redacted context. No failed setup proceeds to interactive attachment.

## Type changes

The fragment describes populated records. Omitted source fields receive the defaults described above.
The only SshCfg delta is the `credentials` property and its required entry. Retain every other property and
required entry already present at merge time, including the sibling proposal's fields.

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
        "credentials"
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
        "credentials": {
          "$ref": "#/$defs/SshCredentialsCfg"
        }
      }
    },
    "SshCredentialsCfg": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "git",
        "github",
        "agent",
        "aws",
        "gcp",
        "azure",
        "cloudflare",
        "delivery"
      ],
      "properties": {
        "git": {
          "type": "boolean",
          "default": false
        },
        "github": {
          "type": "boolean",
          "default": false
        },
        "agent": {
          "type": "boolean",
          "default": false
        },
        "aws": {
          "type": "boolean",
          "default": false
        },
        "gcp": {
          "type": "boolean",
          "default": false
        },
        "azure": {
          "type": "boolean",
          "default": false
        },
        "cloudflare": {
          "type": "boolean",
          "default": false
        },
        "delivery": {
          "enum": [
            "env-only",
            "env-file"
          ],
          "default": "env-only"
        }
      }
    }
  }
}
```

## Implementation notes

1. Extend crates/kleya-core/src/config.rs:96 and crates/kleya-cli/src/clap_args.rs:35. Validate conflicts before the launch branch in crates/kleya-cli/src/dispatch.rs:146.
2. Keep planning in crates/kleya-core/src/commands/connect.rs:74 free of credential acquisition. Perform authorized preparation in the execution layer only. Update both render callers and crates/kleya-core/src/bootstrap/render.rs:17.
3. Use synthetic sources and a fake destination. Assert zero secret access on preview, refusal and unsupported images. Test opt-out after an earlier grant, failed replacement, stale sessions, mode checks, identity mismatch and redaction of every observable stream. Exercise plain connect and chained launch separately.

## Merge plan

1. After implementation and verification, apply each named block and update the affected page dates. Keep other SSH options and neighboring CLI sections intact.
2. Add the new definitions. Merge only `credentials` into SshCfg.properties and SshCfg.required. Validate both merge orders against the sibling fragment, including absent source blocks, populated defaults, unknown fields and invalid variants.
3. Reconcile generated help, the guide and affected examples. Verify links and run spec-reviewer against the resulting branch.
4. Set status to Merged, add the merge date and move this file to `changes/merged/`. Repair relative and sibling links and move its entry from [pending changes](../../README.md#change-specs) to history.

## Assumptions and open questions

**Assumptions**

- The operator controls the destination and has independently verified its identity.

**Decisions**

- *Consent.* **Selected transient delivery by default.** Enabling a preset alone cannot authorize persistent storage.
- *Isolation.* **Separated provisioning and remote identities.** A selected AWS profile cannot establish the intended remote account.

**Open questions**

- Should future versions support a separate HTTPS Git credential broker? This proposal excludes it.

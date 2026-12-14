# Change — SSH forwarding and one-shot directory sync

**Status:** Merged · **Merged:** 2026-12-14 · **Date:** 2026-05-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Revised 2026-12-14. Add typed port and socket forwards and a required one-shot directory copy when requested.

## Motivation

Operators need a repeatable connection plan that can be inspected without binding sockets or copying files.
The [credential proposal](../2026-05-21-credential-forwarding.md) shares configuration ownership. Neither proposal implicitly activates the other.

## Affected spec pages

| Canonical page | Sections |
|---|---|
| [02-cli-surface.md](../../02-cli-surface.md) | `kleya connect`, `kleya launch` |
| [03-configuration.md](../../03-configuration.md) | Canonical schema, Built-in defaults |
| [06-launch-and-connect.md](../../06-launch-and-connect.md) | `ConnectService::plan` orchestration, Argv assembly |
| [05-bootstrap-rendering.md](../../05-bootstrap-rendering.md) | Template body |
| [07-error-model.md](../../07-error-model.md) | Exit-code mapping |
| [canonical-types.schema.json](../../canonical-types.schema.json) | SshCfg and SshForwardCfg, PortForward, PathForward |

## Proposed changes

### `.specs/02-cli-surface.md` → `kleya connect` (Add)

> Repeatable `-L` and `-R` accept TCP and Unix-socket endpoints in the forms below. Repeatable `--forward-path <local:remote>` requests a one-shot directory sync. The two paths must be nonempty and contain no additional colon. Use configuration for paths containing colons.
> With `--print`, stdout remains one quoted SSH command including normalized forwards. A separate stderr preview lists sync sources and destinations in execution order. No probe, binding, transfer or attachment occurs.

### `.specs/02-cli-surface.md` → `kleya launch` (Add)

> Launch accepts forwarding flags only with `--connect` and without dry-run. Reject other explicit combinations before provisioning. Configured forwards apply only to attachment. Print remains specific to connect.

### `.specs/03-configuration.md` → Canonical schema (Add)

> SshCfg accepts `[ssh.forward]` as SshForwardCfg with ordered port and path arrays. Each PortForward requires direction (local or remote), listen and connect. Each PathForward requires local and remote directory names. Its only mode is rsync-push. Each block rejects unknown fields. These are global SSH options.

### `.specs/03-configuration.md` → Built-in defaults (Add)

> Both arrays default to empty. A path entry defaults to rsync-push. A TCP listener without a bind address resolves to 127.0.0.1 before argument assembly.

### `.specs/06-launch-and-connect.md` → `ConnectService::plan` orchestration (Add)

> Append ad-hoc entries after configured entries in each list. A listener is a bare decimal port, host:port or absolute Unix socket path. A destination is host:port or an absolute Unix socket path. Use brackets for IPv6 and decimal ports 1 through 65535. CLI forwarding joins listener and destination with a colon outside brackets. Socket paths containing colons are unsupported. Reject empty hosts, malformed addresses and relative sockets. Non-loopback listeners require an explicit address.
> Reject duplicate normalized listeners within a direction and duplicate sync destinations. Reject typed forwards combined with raw forwarding options in extra_args. Validate the complete plan before side effects. The preview returns before sync.

### `.specs/06-launch-and-connect.md` → Argv assembly (Add)

> Emit normalized forwards in order after configured extra arguments and before the TTY and destination arguments. Require successful forwarding setup. Forwards last only for the SSH process. A denied bind fails attachment without broadening the listen address.
> After readiness and any authorized session preparation, before process replacement, run requested rsync-push entries sequentially with the resolved identity, endpoint and host-key policy. Copy directory contents without deleting unrelated destination files. Expand a leading home shorthand on the corresponding host. Stop on first failure. Earlier copies can remain. If session credentials were prepared, invoke the same cleanup as for failed attachment. No supervisor or live mounts are involved.

### `.specs/05-bootstrap-rendering.md` → Template body (Add)

> The embedded bootstrap installs rsync. Existing boxes and operator-supplied scripts receive no retroactive installation. A transfer requires working rsync on both ends. Pure network forwarding does not require rsync.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> Malformed or conflicting forwarding plans return ConfigInvalid (2). Missing transfer tools and unsuccessful pre-attach transfers return Io (74), identify the failed entry and prevent attachment. SSH owns failure status after process replacement.

## Type changes

The fragment describes populated records. Omitted source fields receive the defaults described above.
The only SshCfg delta is the `forward` property and its required entry. Retain every other property and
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
        "forward"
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
        }
      }
    },
    "SshForwardCfg": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "port",
        "path"
      ],
      "properties": {
        "port": {
          "type": "array",
          "items": {
            "$ref": "#/$defs/PortForward"
          },
          "default": []
        },
        "path": {
          "type": "array",
          "items": {
            "$ref": "#/$defs/PathForward"
          },
          "default": []
        }
      }
    },
    "PortForward": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "direction",
        "listen",
        "connect"
      ],
      "properties": {
        "direction": {
          "enum": [
            "local",
            "remote"
          ]
        },
        "listen": {
          "type": "string",
          "minLength": 1
        },
        "connect": {
          "type": "string",
          "minLength": 1
        }
      }
    },
    "PathForward": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "local",
        "remote",
        "mode"
      ],
      "properties": {
        "local": {
          "type": "string",
          "minLength": 1
        },
        "remote": {
          "type": "string",
          "minLength": 1
        },
        "mode": {
          "const": "rsync-push",
          "default": "rsync-push"
        }
      }
    }
  }
}
```

## Implementation notes

1. Extend crates/kleya-core/src/config.rs:96 and crates/kleya-cli/src/clap_args.rs:35. Parse and validate before launch. Keep endpoint grammar checks in the typed parser beyond structural JSON validation.
2. Extend crates/kleya-core/src/commands/connect.rs:74 and its argument builder. Use one execution path from both branches of crates/kleya-cli/src/dispatch.rs:146. Pass paths as distinct arguments. Update crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2:4 and both snapshots.
3. Test both directions, TCP/socket combinations, IPv6, boundary ports, loopback normalization, raw conflicts, spaces in paths, missing tools and nonzero transfer status. Use fake processes to verify preview purity and ordering. Reject unsupported destinations before any copy.

## Merge plan

1. After implementation and verification, apply each named block and update the affected page dates. Keep other SSH options and neighboring CLI sections intact.
2. Add the new definitions. Merge only `forward` into SshCfg.properties and SshCfg.required. Validate both merge orders against the sibling fragment, including absent source blocks, populated defaults, unknown fields and invalid variants.
3. Reconcile generated help, the guide and affected examples. Verify links and run spec-reviewer against the resulting branch.
4. Set status to Merged, add the merge date and move this file to `changes/merged/`. Repair relative and sibling links and move its entry from [pending changes](../../README.md#change-specs) to history.

## Assumptions and open questions

**Assumptions**

- The operator controls the destination and has independently verified its identity.

**Decisions**

- *Lifetime.* **Kept forwards tied to SSH.** Closing the connection ends forwarding.
- *Sync.* **Required successful completion for requested copies.** An interactive session cannot silently begin with missing inputs.

**Open questions**

- Should a later proposal cover live directory mounts? They are outside this contract.

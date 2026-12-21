# Kleya specifications

`.specs/` is the only source of Kleya specifications. Start with the [overview](00-overview.md).
Keep current behavior and decisions in the pages below. Put proposed changes in [changes/](changes/)
until they land. Operational guides and implementation plans link here for requirements.

The four Rust crates ship one CLI.
Numbered pages follow the product lifecycle. The architecture and guidelines apply across the workspace.

| Page | Topic |
|---|---|
| [00-overview.md](00-overview.md) | Purpose, goals, non-goals, system shape, scope summary |
| [01-domain-model.md](01-domain-model.md) | Newtypes, regexes, entity tables, lifecycle diagrams for instance / template / key |
| [02-cli-surface.md](02-cli-surface.md) | Commands, flags, environment variables, exit codes |
| [03-configuration.md](03-configuration.md) | Multi-format loader, precedence, canonical schema, validation, round-trip fixtures |
| [04-provider-port.md](04-provider-port.md) | `CloudCompute` and `KeyStore` traits; idempotency contract; AWS adapter mapping |
| [05-bootstrap-rendering.md](05-bootstrap-rendering.md) | User-data template, ghostty terminfo, size budgets, override semantics |
| [06-launch-and-connect.md](06-launch-and-connect.md) | Launch orchestration, key lifecycle, connect flow, SSH probe, cloud-init wait, cancellation |
| [07-error-model.md](07-error-model.md) | `Error` enum, exit-code mapping, adapter boundary |
| [08-testing.md](08-testing.md) | Test tiers, Floci, snapshots, format fixtures, coverage floor |
| [architecture-principles.md](architecture-principles.md) | Crate layout, hexagonal layering, dependency graph, runtime / process model |
| [development-guidelines.md](development-guidelines.md) | Tiger-style rules, named limits, hooks, CI, release process |
| [11-credentials-and-sso.md](11-credentials-and-sso.md) | AWS credentials chain, profile / region resolution, SSO + `aws login` console-credentials via cached tokens, why kleya never owns login |
| [12-remote-service.md](12-remote-service.md) | Enrollment, machine settings, job execution, process I/O, file copy and service updates |
| [canonical-types.schema.json](canonical-types.schema.json) | JSON Schema (Draft 2020-12) for every domain entity, config struct, and error variant |
| [Design guidelines](design-guidelines.md) | Terminal output, keyboard interaction, accessibility and acceptance |

## Change specs

### Proposed

1. [Core daemon (`kleyad`) and Unix-socket capability bus](changes/2026-12-21-core_daemon_and_capability_bus.md)
2. [Unified CLI (`kleya`) and capability management](changes/2026-12-21-unified_cli_and_capabilities.md)
3. [Pluggable Nodes execution service (`kleya-noded`)](changes/2026-12-21-pluggable_nodes_service.md)
4. [Pluggable Spaces distributed workspace filesystem (`kleya-spaced`)](changes/2026-12-17-kleya_space.md)

### Merged

- [Post-quantum hybrids and BLAKE3 migration](changes/merged/2026-12-17-post_quantum_and_blake3.md)
- [Self-update and pushed service updates](changes/merged/2026-12-16_self_update.md)
- [Remote service, bootstrap jobs and coding harnesses](changes/merged/2026-12-14_remote_service.md)
- [Built-in session credential providers](changes/merged/2026-12-14_builtin_session_providers.md)
- [Credential forwarding](changes/merged/2026-05-21-credential-forwarding.md)
- [SSH port forwarding](changes/merged/2026-05-21-ssh-port-forwarding.md)
- [Separate command results from diagnostics](changes/merged/2026-12-14-cli_output.md)
- [Explain commands and consequential options in help](changes/merged/2026-12-14-cli_help.md)
- [Honor explicit AWS profile selection for EC2 and SSM](changes/merged/2026-12-14-aws_profile.md)

## Design history

The May 2026 designs have been consolidated into the pages below. Use version history for the original drafts.

| Design | Where the decisions live |
|---|---|
| May 16 · Bootstrap CLI | [Scope and architecture](00-overview.md), [defaults and launch](06-launch-and-connect.md), [rendering](05-bootstrap-rendering.md) and the domain, interface and development pages above |
| May 18 · Review fixes | [CLI flags and cancellation](02-cli-surface.md), [bootstrap waits and key selection](06-launch-and-connect.md), [payload checks](05-bootstrap-rendering.md) and [EC2 request mapping](04-provider-port.md) |
| May 19 · Spec gaps | [Orphan recovery](06-launch-and-connect.md#keypair-lifecycle), [provider postconditions](04-provider-port.md#idempotency-contract), [regression coverage](08-testing.md#regression-coverage) and [logging](02-cli-surface.md#output-conventions) |
| May 19 · SSO login (withdrawn) | [External authentication and native session consumption](11-credentials-and-sso.md#browser-based-login) |

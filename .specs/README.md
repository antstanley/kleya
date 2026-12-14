# Kleya specifications

Start with the [overview](00-overview.md). The four Rust crates ship one CLI.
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
| [canonical-types.schema.json](canonical-types.schema.json) | JSON Schema (Draft 2020-12) for every domain entity, config struct, and error variant |
| [Design guidelines](design-guidelines.md) | Terminal output, keyboard interaction, accessibility and acceptance |

## Change specs

The [changes directory](changes/) contains proposals outside the current contract.

- [Credential forwarding](changes/2026-05-21-credential-forwarding.md)
- [SSH port forwarding](changes/2026-05-21-ssh-port-forwarding.md)
- [Separate command results from diagnostics](changes/2026-12-14-cli_output.md)
- [Explain commands and consequential options in help](changes/2026-12-14-cli_help.md)
- [Honor explicit AWS profile selection for EC2 and SSM](changes/2026-12-14-aws_profile.md)

[Operational notes and historical drafts](../docs/README.md) retain their original context.

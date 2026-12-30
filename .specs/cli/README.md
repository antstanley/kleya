# Kleya CLI (`kleya`) specifications

**Read first:** Global CLI rules in [`../02-cli-surface.md`](../02-cli-surface.md), configuration in [`../03-configuration.md`](../03-configuration.md), error codes in [`../07-error-model.md`](../07-error-model.md), terminal conventions in [`../design-guidelines.md`](../design-guidelines.md), and credential consent in [`../11-credentials-and-sso.md`](../11-credentials-and-sso.md) apply across `kleya`.

| Page | Topic |
|---|---|
| [`specs/00-overview.md`](specs/00-overview.md) | Purpose, thin-CLI architecture, dependency boundaries, and scope summary |
| [`specs/01-command-tree.md`](specs/01-command-tree.md) | Complete `kleya` subcommand tree, stream discipline, and provider-free bypass guarantees |
| [`specs/02-capability-lifecycle.md`](specs/02-capability-lifecycle.md) | `kleya cap` and `kleya node provider` install/enable/disable/update, trusted `bin_dir` checks, and multi-binary `kleya update` |
| [`specs/03-provisioning-and-orchestration.md`](specs/03-provisioning-and-orchestration.md) | Out-of-process `node-provider/v1` provisioning, single-pass `--space` attach, and Space lease cleanup on terminate |
| [`specs/04-local-library.md`](specs/04-local-library.md) | A Library on the operator's own machine and in one project, without a Node |
| [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for CLI capability/plugin inventory, update plans, and `--json` envelopes |

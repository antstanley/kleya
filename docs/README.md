# Kleya documentation

User-facing guides for operating Kleya Nodes, Spaces, capabilities, and session credentials:

- [Overview & Quickstart](../README.md)
- [Getting Started](getting-started.md) — installation, capabilities, first Node, first Space, and updates
- [Architecture](architecture.md) — Core (`kleyad`), Tier 1 capability bus, Tier 2 plugins, and post-quantum security
- [Configuration](configuration.md) — config search order, TOML/YAML/JSON/JSONC examples, Space configs, and environment variables
- [Nodes Guide](nodes.md) — AWS EC2 & bare-metal/macOS/container Nodes, machine/job docs, harnesses, terminals, file copy, and custom plugins
- [Spaces Guide](spaces.md) — S3/R2/Tigris/MinIO setup, loopback NFSv3 mounts, `jj`/`git` workspaces, artifacts, commit signing, offline behavior, and fencing recovery
- [Credentials Guide](credentials.md) — session presets, built-in providers, `kleya-session-v2` issuer pins, and `kleya-auth-<name>` plugins
- [CLI Reference](cli-reference.md) — every `kleya` command, flag, default, `--json` contract, exit code, and companion binary entrypoint
- [Troubleshooting](troubleshooting.md) — sockets, `bin_dir` trust checks, KMS enrollment, NFSv3 mounts, and exit code `75` recovery

## Contributor & operational docs

- [Contributor Guide](../CONTRIBUTING.md) — workspace layout, tooling, coding conventions, CI, and release process
- [Agent Onboarding](../ONBOARDING.md) — quick orientation for coding agents working on the repository
- [Live AWS E2E Checks](e2e-aws.md) — opt-in live AWS verification for `kleya-node-aws`
- [Windows Session Bridge (WSL)](../tools/windows-session/README.md) — signed PowerShell bridge for Windows Credential Manager under WSL
- [Canonical Specifications](../.specs/README.md) — formal design contracts and JSON Schemas across `core`, `cli`, `nodes`, and `spaces`

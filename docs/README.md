# Kleya documentation

User-facing guides for operating Kleya Nodes, Spaces, capabilities, and session credentials:

- [Overview & Quickstart](../README.md)
- [Getting Started](getting-started.md) — installation, capabilities, first Node, first Space, and updates
- [Architecture](architecture.md) — Core (`kleyad`), Tier 1 capability bus, Tier 2 plugins, and post-quantum security
- [Nodes Guide](nodes.md) — typical topologies, available plugins, AWS EC2 & bare-metal/macOS/container Nodes, machine/job docs, harnesses, terminals, file copy, and custom plugins
- [AWS Setup](aws-setup.md) — let `kleya` make the KMS key and IAM role for EC2 Nodes, permissions, account pin, and removal by hand
- [Spaces Guide](spaces.md) — typical topologies, storage backends & plugins, S3/R2/Tigris/MinIO setup, loopback NFSv3 mounts, `jj`/`git` workspaces, artifacts, commit signing, offline behavior, and fencing recovery
- [Library Guide](library.md) — one definition of skills, MCP servers and plugins for coding harnesses, and how to put it on Nodes
- [Capabilities & Plugins](capabilities.md) — pluggable Tier 1 daemons and Tier 2 stdio plugins, `kleya-ipc` `v1` bus reference, stream claiming, and how to build new capabilities
- [Networking & Encryption](networking.md) — deep dive into `iroh` 1.7 QUIC transport, NAT traversal, DoS fairness, post-quantum handshakes (`ML-KEM-768`, `ML-DSA-65`, `BLAKE3`), `route_key` multiplexing, and at-rest/in-transit encryption
- [Credentials Guide](credentials.md) — session presets, stored secrets, built-in providers, `kleya-session-v2` issuer pins, and `kleya-auth-<name>` plugins
- [Configuration Reference](configuration.md) — config search order, TOML/YAML/JSON/JSONC examples, Space configs, and environment variables
- [CLI Reference](cli-reference.md) — every `kleya` command, flag, default, `--json` contract, exit code, and companion binary entrypoint
- [Troubleshooting](troubleshooting.md) — sockets, `bin_dir` trust checks, KMS enrollment, NFSv3 mounts, and exit code `75` recovery

## Contributor & operational docs

- [Contributor Guide](../CONTRIBUTING.md) — workspace layout, tooling, coding conventions, CI, and release process
- [Agent Onboarding](../ONBOARDING.md) — quick orientation for coding agents working on the repository
- [Live AWS E2E Checks](e2e-aws.md) — opt-in live AWS verification for `kleya-node-aws`
- [Windows Session Bridge (WSL)](../tools/windows-session/README.md) — signed PowerShell bridge for Windows Credential Manager under WSL
- [Canonical Specifications](../.specs/README.md) — formal design contracts and JSON Schemas across `core`, `cli`, `nodes`, and `spaces`

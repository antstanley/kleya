# Kleya Spaces (`kleya-spaced`) specifications

**Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding and testing discipline in [`../development-guidelines.md`](../development-guidelines.md), terminal conventions in [`../design-guidelines.md`](../design-guidelines.md), session credential rules in [`../11-credentials-and-sso.md`](../11-credentials-and-sso.md), Core capability bus rules in [`../core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md), and CLI command conventions in [`../cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) apply across `kleya-spaced`.

| Page | Topic |
|---|---|
| [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, pluggable crate graph, and scope summary |
| [`specs/01-domain-model.md`](specs/01-domain-model.md) | Identifiers, entities, relationships, lease lifecycle, and named limits |
| [`specs/02-namespace-and-vcs.md`](specs/02-namespace-and-vcs.md) | Consistency slices, `jj` workspaces, `git` worktrees, unattended commit signing, local scratch, and `/artifacts` |
| [`specs/03-sparse-storage-and-s3.md`](specs/03-sparse-storage-and-s3.md) | Replicated metadata, FastCDC + BLAKE3 chunks, `.spack` packlets, and S3 conditional writes |
| [`specs/04-mesh-and-credentials.md`](specs/04-mesh-and-credentials.md) | End-to-end `kleya/space/1` tunnel over `kleyad`, serverless discovery, client-side encryption, and Space-attached credentials |
| [`specs/05-loopback-nfs-and-recovery.md`](specs/05-loopback-nfs-and-recovery.md) | Loopback `NFSv3` + `MOUNTv3` server, offline behavior, split-brain fencing, and quarantine |
| [`specs/06-ipc-and-daemon.md`](specs/06-ipc-and-daemon.md) | Local `kleya-spaced` IPC, daemon lifecycle, `kleya-spaced@<space>.service`, and `kleya space` dispatch |
| [`specs/08-local-copy.md`](specs/08-local-copy.md) | Ordinary files on the disk in place of a mount: copying in, passes, what a flush promises, and the end |
| [`specs/09-host-files.md`](specs/09-host-files.md) | Installed packages and build files outside the mount: settings of pnpm, uv and Cargo, links, trust, and lifetime |
| [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for every Spaces entity, wire frame, and local IPC message |

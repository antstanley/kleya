# Kleya Nodes (`kleya-noded` and `node-provider/v1`) specifications

**Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding discipline in [`../development-guidelines.md`](../development-guidelines.md), Core capability bus rules in [`../core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md), and CLI syntax in [`../cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) apply across `kleya-noded` and `kleya-node-<provider>` plugins.

| Page | Topic |
|---|---|
| [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, crate/plugin shape, and scope summary |
| [`specs/01-protocol-and-readiness.md`](specs/01-protocol-and-readiness.md) | `kleya/node/1` protocol over `kleyad` streams, role tags, replay protection, and Node readiness probes |
| [`specs/02-machine-and-jobs.md`](specs/02-machine-and-jobs.md) | `RemoteMachine` `.config/` management, `RemoteJob` execution, and remote/local `TerminalAdapter` |
| [`specs/03-process-io-and-terminals.md`](specs/03-process-io-and-terminals.md) | Pipe zstd framing, PTY handling, backpressure bounds, and process-group cancellation |
| [`specs/04-file-copy.md`](specs/04-file-copy.md) | Streaming BLAKE3 `Fetch`/`Store`, atomic staging, `--force`, and prefix-verified `--resume` |
| [`specs/05-compute-provider-plugins.md`](specs/05-compute-provider-plugins.md) | Out-of-process `node-provider/v1` stdio JSON-RPC plugin contract and reference `kleya-node-aws` binary |
| [`specs/06-library.md`](specs/06-library.md) | Library of skills, MCP servers and plugins: manifest, harness support, bundle, attach, drift and MCP credentials |
| [`specs/07-tasks.md`](specs/07-tasks.md) | Programs that go on without the caller: start, output, stop, supervisor and what they survive |
| [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for `kleya/node/1` frames, readiness config, `NodeDaemonConfig`, and `node-provider/v1` messages |

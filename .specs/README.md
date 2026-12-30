# Kleya specifications

`.specs/` is the only source of Kleya specifications. Start with the [overview](00-overview.md).
Keep current behavior and decisions in the pages below. Put proposed changes in [changes/](changes/)
until they land. Operational guides and implementation plans link here for requirements.

The Cargo workspace ships modular core, CLI, capability, and provider binaries over one shared Unix-socket capability bus and versioned stdio JSON-RPC plugin contracts.
Numbered pages follow the product lifecycle. The architecture and guidelines apply across the workspace.

| Page | Topic |
|---|---|
| [00-overview.md](00-overview.md) | Purpose, goals, non-goals, system shape, scope summary |
| [01-domain-model.md](01-domain-model.md) | Newtypes, regexes, entity tables, and component domain pointers |
| [02-cli-surface.md](02-cli-surface.md) | Commands, flags, environment variables, output conventions, exit codes |
| [03-configuration.md](03-configuration.md) | Multi-format loader, precedence, canonical schema, validation, round-trip fixtures |
| [04-provider-port.md](04-provider-port.md) | *(Deprecated)* Historical in-process `CloudCompute` and `KeyStore` traits (superseded by `nodes/specs/05-compute-provider-plugins.md`) |
| [05-bootstrap-rendering.md](05-bootstrap-rendering.md) | Node bootstrap rendering, ghostty terminfo, size budgets, override semantics |
| [06-launch-and-connect.md](06-launch-and-connect.md) | Node launch orchestration, `kleya/core/1` enrollment, `kleya/node/1` connect, termination, cancellation |
| [07-error-model.md](07-error-model.md) | `Error` enum, exit-code mapping, plugin/adapter boundary |
| [08-testing.md](08-testing.md) | Test tiers, Floci, snapshots, capability-bus/plugin tests, coverage floor |
| [architecture-principles.md](architecture-principles.md) | Crate layout, hexagonal layering, dependency graph, runtime / process model |
| [development-guidelines.md](development-guidelines.md) | Tiger-style rules, named limits, hooks, CI, release process |
| [11-credentials-and-sso.md](11-credentials-and-sso.md) | Operator session auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), native store namespaces, and provider credential isolation |
| [12-remote-service.md](12-remote-service.md) | *(Deprecated)* Historical single-binary remote service spec (superseded by `core/` and `nodes/`) |
| [canonical-types.schema.json](canonical-types.schema.json) | JSON Schema (Draft 2020-12) for shared domain primitives, config, session grants, and error variants |
| [Design guidelines](design-guidelines.md) | Terminal output, keyboard interaction, accessibility and acceptance |

## Component packages

| Package | Binaries / Crates | Scope |
|---|---|---|
| [`core`](core/README.md) | `kleyad` (`kleya-ipc`, `kleya-net`, `kleya-daemon`), `kleya-enroll-aws` | Minimal zero-SDK Core daemon: single `iroh` 1.7 `Endpoint`, PQC host identity, ALPN router, Unix-socket capability bus (`v1`), `enroll-provider/v1` workload helper contract, and capability supervision |
| [`cli`](cli/README.md) | `kleya` (`kleya-cli`, `kleya-auth-aws`) | Unified human and agent CLI, session auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), interactive keyring unlock, and capability/plugin orchestration |
| [`nodes`](nodes/README.md) | `kleya-noded` (`node-core`, `library-store`, `node-daemon`), `kleya-node-aws` | Pluggable Nodes execution daemon (`RemoteMachine`, `RemoteJob`, PTY/pipe `exec` and `harness`, `copy`) and out-of-process stdio JSON-RPC compute provider plugins (`node-provider/v1`) |
| [`spaces`](spaces/README.md) | `kleya-spaced` (`space-core`, `space-nfs`, `space-s3`, `space-daemon`) | Pluggable Spaces sparse NFSv3 filesystem, FastCDC + S3 `.spack`, `jj`/`git` workspaces, and unattended commit signing |

## Change specs

### Proposed

- [Recognise the end of the first boot](changes/2026-12-26-first_boot_readiness.md)
- [AWS resource setup and teardown](changes/2026-12-26-aws_resource_setup.md)
- [More AWS compute backends for Nodes](changes/2026-12-26-aws_compute_backends.md)
- [Keep installed packages and build files outside the mount](changes/2026-12-26-packages_outside_the_mount.md)
- [Shared cache of compiled results for Spaces](changes/2026-12-26-spaces_cache.md)
- [Use a Space on a host that cannot mount it](changes/2026-12-26-space_without_mount.md)
- [Say what a launch waits for and why a Node is not ready](changes/2026-12-26-launch_progress.md)
- [Keep macOS attribute files local and make checkouts on a mount faster](changes/2026-12-26-macos_mount_files.md)
- [Bring a repository into a Space and check out workspaces](changes/2026-12-26-space_repository.md)
- [Give Space commands a profile, a quiet log and complete answers](changes/2026-12-26-space_command_output.md)
- [Start an agent on a Node in one step](changes/2026-12-26-node_agents.md)
- [Keep a lack of memory inside one session](changes/2026-12-26-node_session_limits.md)
- [Let agents on a Node go on without the caller](changes/2026-12-26-node_agent_jobs.md)
- [See the state of all Nodes at once](changes/2026-12-26-node_health.md)
- [Show Nodes that have ended in one line, and remove their records together](changes/2026-12-30-ended_nodes.md)
- [Choose the harnesses and tools of a Node](changes/2026-12-30-node_harnesses.md)
- [Languages and terminal tools for Nodes](changes/2026-12-30-node_tools.md)
- [One login for each harness](changes/2026-12-30-harness_logins.md)
- [Serve OMP and Kiro from a Library, and complete Antigravity](changes/2026-12-27-library_harnesses.md)
- [Start the servers of a Library that get a secret outside the project, on Nodes too](changes/2026-12-30-library_server_directory.md)
- [Update all of Kleya on a Node with one command](changes/2026-12-30-node_update_all.md)

### Merged

- [Notice hosts of a Space with an older Kleya, and keep them from harming the others](changes/merged/2026-12-30-space_versions.md)
- [Name the writes that a Space has refused](changes/merged/2026-12-30-refused_writes.md)
- [Keep the file with the AWS login whole](changes/merged/2026-12-30-aws_login_file.md)
- [Use a Library on the operator's own machine and in one project](changes/merged/2026-12-27-library_use.md)
- [Attach a Library of skills, MCP servers and plugins to Nodes](changes/merged/2026-12-26-node_library.md)
- [Say how to begin in an empty workspace, and make its worktree](changes/merged/2026-12-29-space_begin.md)
- [Check with a logged-in Kiro CLI that it understands a Library](changes/merged/2026-12-28-library_kiro_checks.md)
- [New Nodes get Node.js from mise](changes/merged/2026-12-28-node_mise.md)
- [Make `jj` safe and complete in a Space](changes/merged/2026-12-27-jj_first_class.md)
- [One name, one Node, and an end for the record of a machine that is gone](changes/merged/2026-12-27-node_names.md)
- [Choose where the local store of a Space lies, and move it](changes/merged/2026-12-26-local_store_location.md)
- [`kleya space init` never makes a second Space in a prefix](changes/merged/2026-12-26-space_init_prefix.md)
- [`kleya space init` never replaces a Space](changes/merged/2026-12-26-space_init_keeps_keys.md)
- [Durable Spaces edits](changes/merged/2026-12-23-spaces_durability.md)
- [Parallel, adaptive and configurable Spaces hydration](changes/merged/2026-12-23-spaces_hydration.md)
- [Publish shared Spaces data between hosts](changes/merged/2026-12-23-spaces_shared_publication.md)
- [Pluggable Spaces distributed workspace filesystem (`kleya-spaced`)](changes/merged/2026-12-17-kleya_space.md)
- [Pluggable Nodes execution service (`kleya-noded`)](changes/merged/2026-12-21-pluggable_nodes_service.md)
- [Unified CLI (`kleya`) and capability management](changes/merged/2026-12-21-unified_cli_and_capabilities.md)
- [Core daemon (`kleyad`) and Unix-socket capability bus](changes/merged/2026-12-21-core_daemon_and_capability_bus.md)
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
| May 18 · Review fixes | [CLI flags and cancellation](02-cli-surface.md), [bootstrap waits](06-launch-and-connect.md), [payload checks](05-bootstrap-rendering.md) and [compute provider plugins](nodes/specs/05-compute-provider-plugins.md) |
| May 19 · Spec gaps | [Compute provider plugins](nodes/specs/05-compute-provider-plugins.md), [regression coverage](08-testing.md#regression-coverage) and [logging](02-cli-surface.md#output-conventions) |
| May 19 · SSO login (withdrawn) | [External authentication and native session consumption](11-credentials-and-sso.md#browser-based-login) |

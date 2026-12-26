# Change: Attach a Library of skills, MCP servers and plugins to Nodes

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Target:** nodes, cli

An operator will define a Library once: a directory with a manifest of skills, MCP servers and plugins, and a lock file with a digest of every file. `kleya library attach` and `kleya launch --library` will send it to Nodes over `kleya/node/1`. `kleya-noded` will install it at user level for Claude Code, Codex, OpenCode, Grok Build, Cursor CLI and Antigravity CLI, record what it wrote, and report drift. Secrets of MCP servers will be delivered from existing session presets and stay in memory.

---

## Motivation

Every coding harness has its own place and format for MCP servers, and its own plugin manager. An operator with several Nodes and more than one harness repeats the same setup for each pair, and nothing shows whether two Nodes offer an agent the same tools. `RemoteMachine.files` does not help: it writes only below `.config/`, replaces whole files, and holds 1 MiB of text in total, while most harnesses read other directories and keep the user's own settings in the same file.

Skills and plugins now have vendor-neutral formats that most harnesses read, and the way each harness declares an MCP server differs in syntax more than in meaning. Kleya can therefore take one definition and write the form that each harness expects.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/nodes/specs/06-library.md` | The whole feature: manifest, harness support, lock, attach, status, credentials and limits |
| [`01-domain-model.md`](../01-domain-model.md) | Add `LibraryName` |
| [`nodes/README.md`](../nodes/README.md) | List the new page |
| [`nodes/specs/00-overview.md`](../nodes/specs/00-overview.md) | Add a goal and a non-goal |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Add three requests, stream role `9` and the control requests of `kleya-noded` |
| [`nodes/specs/02-machine-and-jobs.md`](../nodes/specs/02-machine-and-jobs.md) | Refuse a machine document that conflicts with the Library |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add the `kleya library` group, its commands and exit codes |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | Attach the Library during a launch |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `kleya library` and the options of `kleya launch` |
| [`03-configuration.md`](../03-configuration.md) | Add `default_library` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Add the Library to the order of a launch |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Add `mcp-<name>` presets and delivery to `kleya-noded` |
| [`08-testing.md`](../08-testing.md) | Add coverage |
| [`canonical-types.schema.json`](../canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json) and [`cli`](../cli/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

Each pull request changes the user documentation of what it adds: a new `docs/library.md`, [`docs/README.md`](../../docs/README.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/credentials.md`](../../docs/credentials.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md) with its `evals/evals.json`, and the specification map of [`AGENTS.md`](../../AGENTS.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/06-library.md` (Add, new page)

> # 06 — Library of Skills, MCP Servers and Plugins
>
> **Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** nodes
>
> A **Library** is a named set of skills, MCP servers and plugins that an operator defines once and attaches to Nodes. `kleya` validates and pins it, and `kleya-noded` installs it for every supported coding harness. The types are in [`canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json).
>
> ---
>
> ## Manifest
>
> A Library is a directory with a `library.toml`, a `library.lock` and any local contents. `kleya library` finds `<name>` at `~/.config/kleya/libraries/<name>/`, or below `KLEYA_LIBRARIES_DIR` if that is set. An argument that contains `/` is the path of such a directory. The directory can be a Git repository that several operators share.
>
> ```toml
> version = 1
> # Optional. Default: every harness in "Supported harnesses".
> harnesses = ["claude-code", "codex", "opencode", "grok", "cursor"]
>
> [skills.review]                         # a directory beside library.toml
> path = "skills/review"
>
> [skills.release]                        # a directory in a Git repository
> git = "https://github.com/example/agent-skills"
> ref = "v1.4.0"
> subdir = "skills/release"
>
> [mcp.docs]                              # Streamable HTTP
> url = "https://mcp.example.com/docs"
> headers = { X-Tenant = "public" }
> bearer = { credential = "mcp-docs", variable = "DOCS_TOKEN" }
>
> [mcp.issues]                            # stdio
> command = "npx"
> args = ["-y", "@example/issues-mcp@2.1.0"]
> env = { LOG_LEVEL = "warn", ISSUES_TOKEN = { credential = "github", variable = "GH_TOKEN" } }
>
> [plugins.deploy]                        # an Agent Plugins package
> git = "https://github.com/example/deploy-plugin"
> ref = "v0.3.0"
> omit = ["hooks"]
>
> [plugins.deploy.mcp.deployment-api]     # settings for one server of the plugin
> bearer = { credential = "mcp-deploy", variable = "DEPLOY_TOKEN" }
> ```
>
> | Item | Meaning |
> |---|---|
> | `[skills.<label>]` | A directory with a `SKILL.md`, or a directory whose immediate children have one. The skill's `name` decides where it is installed; the label only names the entry |
> | `[mcp.<name>]` | One MCP server: either `command` with `args`, `env` and `cwd`, or `url` with `headers` and `bearer`. `cwd` is relative to the home directory of the Node |
> | `[plugins.<label>]` | A directory with a `plugin.json` |
> | `harnesses` on a server | Limits this server to some of the Library's harnesses |
>
> `library.toml` rejects unknown fields and duplicate keys. Two items that would install a skill or a server of the same name are an error. The name `kleya-library` is reserved.
>
> Skills follow the Agent Skills specification: `name` is 1–64 characters of `a-z`, `0-9` and single inner hyphens, and `description` is 1–1,024 characters. A skill that breaks the specification fails validation.
>
> A literal in `args`, `env`, `cwd`, `url` or `headers` that contains `${`, `{{`, `{env:` or `{file:` is refused, because some harnesses expand it and others do not. Only the placeholders of a plugin are allowed, in its own files.
>
> ## Neutral plugin
>
> A plugin is a package in the vendor-neutral Agent Plugins 1.x format: a `plugin.json` at its root, with `skills/<name>/SKILL.md` and `mcp.json` in their fixed places. Kleya does not install it through the plugin manager of any harness. It takes the parts that every supported harness can use, skills and MCP servers, and installs them like the Library's own.
>
> | Part of the package | Treatment |
> |---|---|
> | `skills/` | Each skill is installed under its own name |
> | `mcp.json`, `stdio` and `streamable-http` | Each server is installed under its own name |
> | `${PLUGIN_ROOT}`, `${PLUGIN_DATA}` | Replaced by absolute paths on the Node, and set in the environment of the plugin's stdio servers |
> | `mcp.json`, `sse` | No common support. Refused unless `omit` lists `mcp.<server>` |
> | `hooks.json` | No common support. Refused unless `omit` lists `hooks` |
> | `extensions` and client-specific directories | Refused unless `omit` lists `extensions` |
> | Any other entry at the root | Shipped with the package. `kleya library check` names it as unused |
>
> A package with only a client-specific manifest, such as `.claude-plugin/plugin.json`, is not a neutral plugin. Its `skills/` directory can be used as a `[skills.<label>]` source, and its MCP servers are declared in `library.toml`.
>
> ## Supported harnesses
>
> An adapter for each harness is built into `node-core`. It is a pure function from the Library and the paths of the Node to files and configuration entries. All adapters named by the Library run on every attach, whether the harness is installed or not, so a harness that is installed later finds the Library in place.
>
> | Harness | Skills | MCP servers |
> |---|---|---|
> | `claude-code` | `~/.claude/skills/<name>/` | Plugin directory `~/.claude/skills/kleya-library/` with `.claude-plugin/plugin.json` and `.mcp.json` |
> | `codex` | `~/.agents/skills/<name>/` | `[mcp_servers.<name>]` in `~/.codex/config.toml` |
> | `opencode` | `~/.agents/skills/<name>/` | `mcp.servers.<name>` in `~/.config/opencode/opencode.json` or `opencode.jsonc` |
> | `grok` | `~/.agents/skills/<name>/` | `[mcp_servers.<name>]` in `~/.grok/config.toml` |
> | `cursor` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.cursor/mcp.json` |
> | `antigravity` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.gemini/config/mcp_config.json` |
>
> `~/.agents/skills/` is written for every Library, so any other harness that reads the shared location gets the skills too, but no MCP servers. `kleya library check` states this limit.
>
> Only the user-level configuration is written. A project's own configuration is never touched, and where a harness lets a project override the user level, it still does.
>
> | Feature | claude-code | codex | opencode | grok | cursor | antigravity |
> |---|---|---|---|---|---|---|
> | stdio, Streamable HTTP, fixed headers | Yes | Yes | Yes | Yes | Yes | Yes |
> | Credential in `env` | `${X}` | `env_vars` | `{env:X}` | `${X}` | `${env:X}` | Refused |
> | Credential in a header or `bearer` | `${X}` | `env_http_headers` | `{env:X}` | `${X}` | `${env:X}` | Refused |
> | `cwd` | Wrapper | Yes | Yes | Wrapper | Wrapper | Yes |
>
> *Wrapper* means that the server is started as `/bin/sh -c 'cd "$1" && shift && exec "$@"' sh <cwd> <command> <args>`. A plugin's command that begins with `./` becomes an absolute path, and its server starts in the plugin's root unless it says otherwise. *Refused* means that validation fails, on the operator's machine and before any Node is contacted, until the server's `harnesses` leaves that harness out. Nothing is dropped without an entry in the manifest that says so.
>
> ## Sources, lock and digest
>
> | Source | Fields | Pinned by |
> |---|---|---|
> | Local directory | `path`, below the Library directory | BLAKE3 tree digest |
> | Git | `git` (`https://` or `ssh://`, no password), `ref`, optional `subdir` | Commit ID and BLAKE3 tree digest |
>
> `kleya library lock` resolves every item, reads its files and writes `library.lock`. The tree digest covers the path, size, executable bit and BLAKE3 digest of each file. Symlinks, submodules, special files, Git LFS pointers and paths that are absolute, contain `..`, differ only by case or are not UTF-8 are refused.
>
> Git items are read with the operator's `git` from a bare repository, without a checkout, hooks or the `ext` transport, and without a password prompt. `kleya` keeps the files in `~/.cache/kleya/library/<tree digest>/` and checks the digest whenever it reads them.
>
> Contents are never fetched by the Node. The controller sends a **bundle**: an index (`LibraryIndex`, canonical JSON of at most 1 MiB) followed by the bytes of each file in the order of the index. The **Library digest** is the BLAKE3 digest of the index, which names the digest of every file. Two Nodes with the same Library digest have the same bytes. `library.lock` records it.
>
> A Library is **locked** if `library.toml`, the local contents and `library.lock` agree. Commands that contact a Node refuse a Library that is not. A changed file or a moved Git tag therefore reaches a Node only after `kleya library lock` and `kleya library attach`. Without `--update`, `lock` keeps the commit of each Git item whose entry has not changed.
>
> A server's command often fetches a program when it starts. The program must then be pinned in `args`:
>
> | Command | Requirement |
> |---|---|
> | `npx`, `bunx`, `pnpm dlx` | The package has an exact version (`name@1.2.3`) |
> | `uvx`, `pipx run` | The package has an exact version (`name==1.2.3` or `name@1.2.3`) |
> | `docker run`, `podman run` | The image has a digest (`@sha256:…`) |
>
> `floating = true` on a server lifts this and is shown by `check`, `lock` and `show`. An exact version does not pin the dependencies of a package. For identical bytes, a plugin ships the server and starts it as `./bin/<name>`.
>
> ## Attach
>
> A Node has at most one Library. Attaching another replaces it. `library-attach` carries the index and, if the Node does not have this digest, the files on a `LIBRARY` stream. `kleya-noded` does the following. From step 3 on, it holds the lock that also protects the machine settings, so an upload does not hold up other work.
>
> 1. Check the index and every limit, and run the same validation as the controller.
> 2. Write the files to a temporary directory (`0700`; files `0600`, or `0700` if executable), and check the size and digest of each.
> 3. Finish or roll back an interrupted change, and rename the directory to `<state_dir>/library/<digest>/`.
> 4. Render every adapter, and compare the result with the ownership record and the files on disk. Stop here with a report for `--dry-run`, for a conflict, or if nothing differs.
> 5. Write the intended state to `pending-library.json`, then the files and entries, each by an atomic rename, then `library.json`. Remove the journal and the contents of the previous digest.
> 6. Look up the command of each stdio server.
>
> If a write fails, the previous state is restored. If `kleya-noded` stops in the middle, the next request rolls the change forward, or back if that fails, before it does anything else.
>
> **Ownership.** `library.json` records each file that Kleya wrote with its digest and mode, and each configuration entry with the digest of its value. Two shapes are written:
>
> - *Owned directory* — a skill, or the plugin directory for `claude-code`. The files are copies, because not every harness documents that it follows symlinks.
> - *Merged entry* — one key for each server in a file that also holds the user's settings. All other keys, comments and the formatting stay as they are. A file that does not parse, and an OpenCode directory with both `opencode.json` and `opencode.jsonc`, is a conflict.
>
> A harness may write its configuration file at the same time. `kleya-noded` reads the file again right before the rename and starts the merge again if it changed, at most `LIBRARY_MERGE_ATTEMPTS_MAX` times. A rollback merges the previous entries back and does not restore the whole file.
>
> **Conflicts.** These refuse the whole attach, and nothing is changed:
>
> | Situation | With `--force` |
> |---|---|
> | A skill directory or server entry of the same name exists and Kleya did not write it | Refused |
> | `RemoteMachine.files` manages the file, or its `env` moves a harness's configuration (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `XDG_CONFIG_HOME`) | Refused |
> | A path leads through a symlink | Refused |
> | Something that Kleya wrote was changed or removed since | Overwritten |
>
> `kleya node configure` refuses a machine document that would cause the second conflict. Otherwise the machine settings and the Library do not depend on each other, and configuring one keeps the other.
>
> **Detach.** Kleya removes the files and entries that it owns, then the directories and files that it created if they are empty, then the stored contents, plugin data and credentials. If an owned item was modified, `detach` removes nothing and names it. `--force` removes modified items as well. An item that is already gone is no obstacle.
>
> A plugin's `${PLUGIN_DATA}` is `<state_dir>/library/data/<label>/`. It survives an update and is deleted when the plugin leaves the Library. A running harness keeps the servers that it started. Most harnesses read a changed Library only when they start.
>
> ## Status and drift
>
> `library-status` compares the disk with the ownership record and changes nothing. `kleya library status` adds the comparison with the lock on the operator's machine:
>
> | State | Meaning |
> |---|---|
> | `current` | The Node has the locked digest, and every item is as written |
> | `outdated` | The Node has another digest of this Library, or a newer `kleya-noded` would write it differently |
> | `drifted` | An item was changed or removed on the Node. Takes precedence over `outdated` |
> | `unknown` | The Node has a Library that this machine has no lock for |
> | `none` | No Library is attached |
> | `unreachable` | The Node did not answer within `LIBRARY_STATUS_TIMEOUT_SECONDS` |
>
> The report names at most `LIBRARY_REPORT_ITEMS_MAX` items and gives the total. Status detects accidents and edits. It does not prove anything about a Node whose user account is hostile, because the harness runs under the same account as `kleya-noded`.
>
> ## Credentials for MCP servers
>
> `library.toml` never holds a secret. It names a [session preset](../11-credentials-and-sso.md#session-provider-contract) and one of its variables. A literal value is refused for the headers `Authorization`, `Proxy-Authorization` and `Cookie`, and for any header or environment variable whose last words are `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `PRIVATE_KEY`, in any case and with `-` or `_` between words.
>
> `kleya library creds sync NAME --node HANDLE` runs the `describe` step for each preset, asks for consent on the terminal, runs `issue`, and sends the packet to `kleya-noded` in `CoreFrame::CapabilityControl` over `kleya/core/1`, which has a post-quantum key exchange. The question names the Node, each server with its command or URL, each variable and the expiry. `--creds` on `kleya library attach` and `kleya launch` does the same after the attach.
>
> - `kleya-noded` keeps the values in memory only and wipes them at expiry, on `creds revoke`, on detach, when another digest is attached, and when it stops. No request returns them.
> - The packet names the Library digest. A Node with another digest refuses it, so a changed server never receives a secret that was approved for an earlier one.
> - The values are environment variables of programs started with `kleya node harness`, `kleya node terminal` and the shell of `kleya connect`. `kleya node exec` and jobs do not get them.
> - Configuration files hold only the reference that the harness expands. A stdio variable keeps its name. A header is delivered as `KLEYA_MCP_<SERVER>__<HEADER>`, in upper case with `_` for `-`, and includes `Bearer ` for `bearer`. Two headers of one server that give the same name are refused.
> - Two servers cannot use one variable name for different sources. Names that Kleya sets (`HOME`, `USER`, `LANG`, `PATH`) and the variables of the `agent` preset are refused, because a harness would use the latter for its own login.
>
> A program gets the values that are present when it starts. After an expiry, the operator runs `creds sync` and restarts the harness.
>
> **What a Node can leak.** Every process of the harness, including each MCP server and each command that the agent runs, can read all delivered values. A credential must therefore be limited in scope and time. `kleya node revoke` cannot take values back from a Node that ignores it; they end at their expiry, or when their issuer revokes them.
>
> ## Missing programs
>
> Kleya installs no harness and no runtime. After an attach and for each status, `kleya-noded` looks up the command of every stdio server on the `PATH` that harnesses get. A command that is missing or not executable is reported with its server. The Library stays attached, because a job or the operator may add the program later.
>
> ## Reviewing what a Library runs
>
> A skill is a set of instructions that an agent follows, and an MCP server is a program that runs with the rights of the development user. `kleya library lock` therefore prints what changed before it writes: added, removed and changed files by item, the old and new commit, and every command, URL, header name and credential. `--dry-run` prints it without writing. The digests prove that the Node has what was locked, not that the contents are harmless.
>
> ## Outside the scope
>
> - Hooks, subagents, commands, rules, output styles, language servers and every other harness setting.
> - Project-level configuration, and configuration that belongs to `root`.
> - Installing harnesses, runtimes or MCP servers, and running a registry or marketplace.
> - OAuth logins of remote MCP servers. The harness runs them, and its tokens stay in its own files on the Node.
> - Several Libraries on one Node, a Library that includes another, and npm or OCI packages as sources.
> - Sending a Library through a Space.
>
> ## Limits
>
> | Constant | Value | Purpose |
> |---|---|---|
> | `LIBRARY_BYTES_MAX` | `67_108_864` | Sum of the file sizes of one Library (64 MiB) |
> | `LIBRARY_FILE_BYTES_MAX` | `33_554_432` | One file (32 MiB) |
> | `LIBRARY_FILES_MAX` | `4_096` | Files in one Library |
> | `LIBRARY_PATH_BYTES_MAX` | `256` | Path of a file in the index |
> | `LIBRARY_INDEX_BYTES_MAX` | `1_048_576` | Index; the limit of `Payload` |
> | `LIBRARY_MANIFEST_BYTES_MAX` | `262_144` | `library.toml`, and `library.lock` |
> | `LIBRARY_SKILLS_MAX` | `128` | Skills, including those of plugins |
> | `LIBRARY_SERVERS_MAX` | `32` | MCP servers, including those of plugins |
> | `LIBRARY_PLUGINS_MAX` | `32` | Plugins |
> | `LIBRARY_CREDENTIAL_VALUES_MAX` | `32` | Variables in one packet |
> | `LIBRARY_CREDENTIAL_BYTES_MAX` | `32_768` | Serialized packet; fits `IPC_FRAME_BYTES_MAX` after base64 |
> | `LIBRARY_CONFIG_BYTES_MAX` | `1_048_576` | Harness configuration file that Kleya edits |
> | `LIBRARY_REPORT_ITEMS_MAX` | `64` | Items named in one report |
> | `LIBRARY_MERGE_ATTEMPTS_MAX` | `4` | Attempts to merge into a file that changes |
> | `LIBRARY_STATUS_NODES_MAX` | `8` | Nodes that one `status` asks at a time |
> | `LIBRARY_STATUS_TIMEOUT_SECONDS` | `10` | Limit for each Node in `status` |
> | `LIBRARY_GIT_TIMEOUT_SECONDS` | `120` | Limit for one `git` command |
>
> Compile-time assertions: `LIBRARY_FILE_BYTES_MAX <= LIBRARY_BYTES_MAX`, `LIBRARY_INDEX_BYTES_MAX == FILE_MAX`, and `LIBRARY_CREDENTIAL_BYTES_MAX.div_ceil(3) * 4 < IPC_FRAME_BYTES_MAX`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The harnesses read the user-level locations listed under [Supported harnesses](#supported-harnesses).
> - The harness runs as the development user, with the home directory that `kleya-noded` uses.
>
> **Decisions**
>
> - *One format for all harnesses.* **Skills in the Agent Skills format, plugins in the Agent Plugins format, and MCP servers in Kleya's own table.** The first two are published, vendor-neutral formats. No such format covers credentials for MCP servers.
> - *Take plugins apart.* **Install the skills and servers of a plugin, not the plugin.** Harnesses differ in how they install plugins and in what they load from them, while all of them load skills and MCP servers.
> - *Built-in adapters.* **Pure functions in `node-core`, not data files or a third plugin tier.** The harnesses differ in format, placeholders and file ownership, which a table does not cover, and a separate process would get write access to the home directory for little gain.
> - *Fail instead of dropping.* **Validation refuses what a selected harness cannot express.** The operator records an exception in the manifest, where a reviewer sees it.
> - *Push over `kleya/node/1`.* **Not through a Space.** Every Node has this path, and one path is enough for at most 64 MiB.
> - *Separate from `RemoteMachine`.* **Own store, journal and requests.** `RemoteMachine` replaces whole files below `.config/`, while a Library writes outside it and merges into files of the user.
> - *No replacement of the user's items.* **`--force` covers only what Kleya wrote.** An operator can rename an item in the Library, but Kleya cannot restore a lost one.
> - *Credentials as environment variables.* **Not a Kleya process between the harness and its servers.** Such a process could give each server only its own secret, but it would have to carry HTTP for remote servers and run for as long as the harness.
> - *Copies, not symlinks.* **Each skill is written up to twice.** Only some harnesses document that they follow symlinks.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/01-domain-model.md` → Identifiers and names (Add)

> | `LibraryName` | `^[a-z][a-z0-9-]{0,31}$`, not `kleya-library` | 32 | [model/primitives.rs](../../crates/kleya-core/src/model/primitives.rs) |

### `.specs/nodes/README.md` → page table (Add)

> | [`specs/06-library.md`](#specsnodesspecs06-librarymd-add-new-page) | Library of skills, MCP servers and plugins: manifest, harness support, lock, attach, drift and MCP credentials |

### `.specs/nodes/specs/00-overview.md` → Goals and Non-goals (Add)

Goal 6:

> 6. Give every coding harness on every chosen Node the same skills and MCP servers from one pinned definition (see [`06-library.md`](#specsnodesspecs06-librarymd-add-new-page)).

Non-goals:

> - Installing coding harnesses or the runtimes of MCP servers, and managing other settings of a harness than its skills and MCP servers.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Stream roles and control framing (Modify)

Current text:

> (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, or `store`)

Becomes:

> (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, `store`, `library-attach`, `library-detach`, or `library-status`)

Add to the role table:

> | `9` (`LIBRARY`) | Controller → Node | `LibraryIndex` (`<= 1 MiB`), then the files in its order if `content` is set, as one zstd level 1 stream |

Add after the role table:

> A `library-*` request is answered with `NodeFrame::Library`, which carries a `LibraryReport`, or with `Invalid` or `Failed`. `Invalid` covers a bad index or content, and `content: false` for a digest that the Node does not have, unless it is a dry run. A request that is refused because of conflicts or changed items gets a `Library` frame with `changed: false` that names them in the state `conflict`, `modified` or `missing`. `library_env` in `run` adds the [credentials of the Library](#specsnodesspecs06-librarymd-add-new-page) to the environment of the program. `kleya node harness` sets it and `kleya node exec` does not.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

> only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, or `STORE`); `Fetch` changes nothing on the Node and is never recorded as begun, while `Terminal` carries no controller stream and begins on read.

Becomes:

> only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, `STORE`, or `LIBRARY`); `Fetch` and `library-status` change nothing on the Node and are never recorded as begun, while `Terminal` and `library-detach` carry no controller stream and begin on read.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Add)

> ## Control socket
>
> `<run>/caps/nodes/default.sock` accepts one `NodeControlRequest` for each connection and answers with a `NodeControlReply`. The paired controller reaches it with `CoreFrame::CapabilityControl` over `kleya/core/1`; on the Node, processes of the same user can connect to it. `health` returns the revision. `library-credentials` stores the values for the attached Library digest and replaces all earlier ones. `library-credentials-revoke` wipes them. No request returns a value.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Machine settings (`RemoteMachine`) (Add)

Append to the paragraph:

> A document that manages a file into which the [Library](#specsnodesspecs06-librarymd-add-new-page) of the Node has written, or that moves the configuration directory of one of its harnesses, is refused before anything is changed. The Library is not part of `RemoteMachine` and stays attached when settings are replaced.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

Add to the table:

> | **Library (local)** | `kleya library list\|show\|check\|lock` | No | None |
> | **Library (Nodes)** | `kleya library attach\|detach\|status\|creds` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |

### `.specs/cli/specs/01-command-tree.md` → Library (Add)

> ## Library
>
> ```text
> kleya library list [--json]
> kleya library show <LIBRARY> [--json]
> kleya library check <LIBRARY> [--json]
> kleya library lock <LIBRARY> [--update [<LABEL>...]] [--dry-run] [--json]
> kleya library attach <LIBRARY> --node HANDLE... [--dry-run] [--force] [--creds] [--json]
> kleya library detach --node HANDLE... [--dry-run] [--force] [--json]
> kleya library status [--node HANDLE...] [--json]
> kleya library creds sync <LIBRARY> --node HANDLE
> kleya library creds revoke --node HANDLE
> ```
>
> | Command | Effect |
> |---|---|
> | `list` | The Libraries of this machine, and whether each is locked |
> | `show` | The resolved skills, servers and plugins, their pins, and where each harness gets them |
> | `check` | Validate the manifest and, if it is locked, the contents. Contacts neither a Node nor a Git server |
> | `lock` | Resolve the sources, print the difference and write `library.lock`. `--update` moves Git items to what their `ref` names now: all, or the labels given |
> | `attach` | Install or update the Library. Does nothing if the Node has it unchanged |
> | `detach` | Remove it |
> | `status` | State of each named Node, or of every paired one |
> | `creds` | Deliver or wipe the credentials of the MCP servers |
>
> `attach` and `detach` treat the Nodes one after another, and a failure does not stop the next. For each Node, stdout gets one line with the outcome and one for each item that is changed, in conflict or has a missing command. `--dry-run` prints the same and changes nothing. If credentials are still needed, stderr names the `creds sync` command. `creds sync` and `--creds` need a terminal for the consent.
>
> | Situation | Exit |
> |---|---|
> | Done, and nothing is left to do | `0` |
> | `attach`: the Library is in force, but a command is missing or a credential has no value | `1` |
> | `status`: a Node is not `current`, or has a missing command or credential. A Node in the state `none` counts only if it was named | `1` |
> | `lock --dry-run`: the lock would change | `1` |
> | Invalid manifest, stale lock, unsupported item, conflict, or changed items without `--force` | `2` |
> | Consent declined | `10` |
> | The Node or a Git server did not answer, or a write failed | `74` |
>
> If Nodes end differently, the first of `74`, `2`, `10` and `1` that occurred is the exit code.

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

>   5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Becomes:

>   5. Applies `RemoteMachine`, attaches the [Library](#specsnodesspecs06-librarymd-add-new-page), runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

In step 1, add "the Library and its lock" to the validated local inputs.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

>              [--machine FILE] [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

Becomes:

>              [--machine FILE] [--library LIBRARY | --no-library] [--creds]
>              [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

Add to the block, after `kleya node revoke`:

> kleya library <list|show|check|lock|attach|detach|status|creds> ...

Add below [`kleya node` and `kleya space`](../02-cli-surface.md#kleya-node-and-kleya-space):

> - `kleya library` defines a [Library](#specsnodesspecs06-librarymd-add-new-page) of skills, MCP servers and plugins, and attaches it to paired Nodes. See [Library](#specsclispecs01-command-treemd--library-add).
> - `kleya launch` attaches the Library of `--library`, or else `default_library`. `--no-library` attaches none. `--creds` needs a Library and a terminal, and asks for the credentials of its MCP servers before the Node is launched and issues them after the attach.

### `.specs/03-configuration.md` → Canonical schema (Modify)

Add to the example, after `default_provider`:

> # Optional Library that `kleya launch` attaches unless `--library` or `--no-library` is given.
> default_library = "team"

Current text:

> on `default_provider`, `capabilities`, `credentials`, and `providers`, while keeping

Becomes:

> on `default_provider`, `default_library`, `capabilities`, `credentials`, and `providers`, while keeping

### `.specs/03-configuration.md` → Built-in defaults, Validation (Add)

> | `default_library` | `None` | Optional Library for `kleya launch`. Existing Nodes are not changed by it |

> - `default_library`, when present, validates as a `LibraryName` (`^[a-z][a-z0-9-]{0,31}$`, not `kleya-library`). Whether it exists is checked when a launch uses it.

### `.specs/06-launch-and-connect.md` → order of a launch (Modify)

Current text:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages.

Becomes:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, attach the Library, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages.

Append to the paragraph:

> `--library` counts as one of these options. `default_library` does not: with `--no-wait-bootstrap`, it is not attached, and stderr names the `kleya library attach` command. `--enrollment fingerprint` returns before the Node is paired and names that command in both cases. An invalid or unlocked Library fails before anything is launched. A missing command of an MCP server is a warning here and does not change the exit code.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Add to the preset table:

> | `mcp-<name>` | The variables that the Library names for this preset. `<name>` is 1–28 characters of `a-z`, `0-9` and `-` |

In the table of built-in sources, add `mcp-<name>` to the eligible presets of `op`, `macos-keychain` and `windows-credential-manager`. The plugin of such a preset is `kleya-auth-mcp-<name>`.

Current text:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons) rather than through legacy SSH `SendEnv` helpers.

Becomes:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced`, or to `kleya-noded` for the [MCP servers of a Library](#specsnodesspecs06-librarymd-add-new-page), rather than through legacy SSH `SendEnv` helpers. For a Library, `kleya` renames each value to the variable that the server's configuration reads, and leaves out every other value of the grant.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the Library manifest, lock and index at each limit, one below and one above it, and the refusal of every unsupported item, secret literal, placeholder, unpinned command, symlink, submodule and unsafe path. Equal contents give equal digests on Linux and macOS.
> - Verify the output of each harness adapter with `insta` snapshots of one Library that uses every feature. Merge into configuration files with comments, foreign keys and unusual formatting, and check that attach followed by detach gives back the original bytes.
> - Verify attach on a loopback Node: a first attach, an unchanged one, an update, a replacement by another Library, a dry run and a detach. Stop `kleya-noded` after each write, and check that the next request ends in the old or the new state and that no user setting is lost.
> - Verify every conflict with and without `--force`, a configuration file that a second process writes during the merge, and the two-way refusal between `RemoteMachine` and the Library.
> - Verify that Library credentials reach `harness`, `terminal` and `connect`, but not `exec`, jobs, files, logs, reports or error messages, and that they are gone after expiry, revocation, detach, another digest and a restart. A packet for another digest is refused.
> - Verify that `kleya launch` attaches the Library between machine settings and the job, that it refuses an unlocked one before it calls the provider, and that a launch that does not wait names the command instead.

---

## Type changes

Additions and changes to `.specs/canonical-types.schema.json`:

```json
{
  "$defs": {
    "LibraryName": {"$comment": "New.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$", "not": {"const": "kleya-library"}},
    "SessionSources": {
      "$comment": "propertyNames also accepts mcp-<name>.",
      "type": "object",
      "default": {},
      "propertyNames": {
        "anyOf": [{"enum": ["git", "github", "agent", "aws", "gcp", "azure", "cloudflare"]}, {"type": "string", "pattern": "^mcp-[a-z0-9][a-z0-9-]{0,27}$"}]
      },
      "additionalProperties": {"$ref": "#/$defs/SessionSource"}
    },
    "Config": {
      "$comment": "Adds default_library.",
      "type": "object",
      "description": "Top-level provider-neutral loaded configuration. Source format may be TOML, YAML, JSON, or JSONC.",
      "additionalProperties": false,
      "properties": {
        "default_provider": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/PluginName"}], "default": null},
        "capabilities": {"$ref": "#/$defs/CapabilitiesCfg"},
        "credentials": {"$ref": "#/$defs/SessionSources"},
        "providers": {"type": "object", "description": "Opaque per-plugin configuration tables validated strictly by each kleya-node-<name> plugin.", "propertyNames": {"$ref": "#/$defs/PluginName"}, "additionalProperties": {"type": "object"}, "default": {}},
        "default_library": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/LibraryName"}], "default": null}
      }
    }
  }
}
```

Additions and changes to `.specs/nodes/specs/canonical-types.schema.json`:

```json
{
  "$defs": {
    "HarnessId": {"$comment": "New.", "enum": ["claude-code", "codex", "opencode", "grok", "cursor", "antigravity"]},
    "SkillName": {"$comment": "New.", "type": "string", "maxLength": 64, "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$"},
    "LibraryServerName": {"$comment": "New.", "type": "string", "maxLength": 32, "pattern": "^[a-z][a-z0-9]*(-[a-z0-9]+)*$", "not": {"const": "kleya-library"}},
    "LibraryLabel": {"$comment": "New. Key of a skill or plugin entry.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,63}$"},
    "EnvName": {"$comment": "New.", "type": "string", "maxLength": 128, "pattern": "^[A-Za-z_][A-Za-z0-9_]*$"},
    "HeaderName": {"$comment": "New.", "type": "string", "maxLength": 64, "pattern": "^[A-Za-z0-9]+([-_][A-Za-z0-9]+)*$"},
    "CredentialRef": {
      "$comment": "New. A session preset and one of its variables.",
      "type": "object",
      "additionalProperties": false,
      "required": ["credential", "variable"],
      "properties": {
        "credential": {"type": "string", "pattern": "^(github|aws|gcp|azure|cloudflare|mcp-[a-z0-9][a-z0-9-]{0,27})$"},
        "variable": {"$ref": "#/$defs/EnvName"}
      }
    },
    "LibrarySource": {
      "$comment": "New. A manifest entry's origin. The tables of the manifest that use it reject other fields.",
      "oneOf": [
        {"type": "object", "required": ["path"], "properties": {"path": {"type": "string", "minLength": 1, "maxLength": 256}}, "not": {"anyOf": [{"required": ["git"]}, {"required": ["ref"]}, {"required": ["subdir"]}]}},
        {"type": "object", "required": ["git", "ref"], "properties": {"git": {"type": "string", "pattern": "^(https|ssh)://", "maxLength": 1024}, "ref": {"type": "string", "minLength": 1, "maxLength": 256}, "subdir": {"type": "string", "minLength": 1, "maxLength": 256}}, "not": {"required": ["path"]}}
      ]
    },
    "LibraryServer": {
      "$comment": "New. http is accepted for a loopback host only. bearer excludes an Authorization header.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["command"], "properties": {"command": {"type": "string", "minLength": 1, "maxLength": 256}, "args": {"type": "array", "maxItems": 256, "items": {"type": "string", "maxLength": 4096}}, "env": {"type": "object", "maxProperties": 64, "propertyNames": {"$ref": "#/$defs/EnvName"}, "additionalProperties": {"anyOf": [{"type": "string", "maxLength": 4096}, {"$ref": "#/$defs/CredentialRef"}]}}, "cwd": {"type": "string", "minLength": 1, "maxLength": 256}, "floating": {"type": "boolean", "default": false}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}},
        {"type": "object", "additionalProperties": false, "required": ["url"], "properties": {"url": {"type": "string", "pattern": "^https?://", "maxLength": 2048}, "headers": {"type": "object", "maxProperties": 32, "propertyNames": {"$ref": "#/$defs/HeaderName"}, "additionalProperties": {"anyOf": [{"type": "string", "maxLength": 4096}, {"$ref": "#/$defs/CredentialRef"}]}}, "bearer": {"$ref": "#/$defs/CredentialRef"}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}}
      ]
    },
    "LibraryManifest": {
      "$comment": "New. library.toml, shown as JSON.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version"],
      "properties": {
        "version": {"const": 1},
        "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}},
        "skills": {"type": "object", "default": {}, "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"$ref": "#/$defs/LibrarySource", "unevaluatedProperties": false}},
        "mcp": {"type": "object", "default": {}, "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"$ref": "#/$defs/LibraryServer"}},
        "plugins": {"type": "object", "default": {}, "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"$ref": "#/$defs/LibrarySource", "properties": {"omit": {"type": "array", "uniqueItems": true, "items": {"type": "string", "pattern": "^(hooks|extensions|mcp\\..+)$"}}, "mcp": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": [], "properties": {"env": {"type": "object", "propertyNames": {"$ref": "#/$defs/EnvName"}, "additionalProperties": {"$ref": "#/$defs/CredentialRef"}}, "headers": {"type": "object", "propertyNames": {"$ref": "#/$defs/HeaderName"}, "additionalProperties": {"$ref": "#/$defs/CredentialRef"}}, "bearer": {"$ref": "#/$defs/CredentialRef"}, "floating": {"type": "boolean", "default": false}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}}}}, "unevaluatedProperties": false}}
      }
    },
    "LibraryLock": {
      "$comment": "New. library.lock, shown as JSON. manifest is the digest of the bytes of library.toml, digest the Library digest.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "manifest", "digest", "skills", "plugins"],
      "properties": {
        "version": {"const": 1},
        "manifest": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"},
        "digest": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"},
        "skills": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["tree"], "properties": {"commit": {"type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$"}, "tree": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}}}},
        "plugins": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["tree"], "properties": {"commit": {"type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$"}, "tree": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}}}}
      }
    },
    "LibraryIndex": {
      "$comment": "New. Skills and plugins map to their root among the files. Object keys and files are sorted by bytes and the JSON has no whitespace, so equal content gives equal bytes. plugin names the plugin of a server, whose command may then start with ./ and whose args, env and cwd may use its placeholders.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "name", "harnesses", "skills", "plugins", "servers", "files"],
      "properties": {
        "version": {"const": 1},
        "name": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"},
        "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}},
        "skills": {"type": "object", "maxProperties": 128, "propertyNames": {"$ref": "#/$defs/SkillName"}, "additionalProperties": {"type": "string", "minLength": 1, "maxLength": 256}},
        "plugins": {"type": "object", "maxProperties": 32, "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"type": "string", "minLength": 1, "maxLength": 256}},
        "servers": {"type": "object", "maxProperties": 32, "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["server"], "properties": {"server": {"$ref": "#/$defs/LibraryServer"}, "plugin": {"$ref": "#/$defs/LibraryLabel"}}}},
        "files": {"type": "array", "maxItems": 4096, "items": {"type": "object", "additionalProperties": false, "required": ["path", "size", "executable", "blake3"], "properties": {"path": {"type": "string", "minLength": 1, "maxLength": 256}, "size": {"type": "integer", "minimum": 0, "maximum": 33554432}, "executable": {"type": "boolean"}, "blake3": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}}}}
      }
    },
    "LibraryItem": {
      "$comment": "New. item is a path below the home directory, with the entry's key for a merged entry.",
      "type": "object",
      "additionalProperties": false,
      "required": ["item", "state"],
      "properties": {
        "item": {"type": "string", "minLength": 1, "maxLength": 400},
        "state": {"enum": ["create", "update", "remove", "modified", "missing", "conflict"]}
      }
    },
    "LibraryReport": {
      "$comment": "New. stale: this kleya-noded would render the attached Library differently. credentials_needed lists the variables that have no value now.",
      "type": "object",
      "additionalProperties": false,
      "required": [
        "name",
        "digest",
        "changed",
        "stale",
        "items",
        "items_total",
        "missing_commands",
        "credentials_needed",
        "credentials_expire"
      ],
      "properties": {
        "name": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"}]},
        "digest": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}]},
        "changed": {"type": "boolean"},
        "stale": {"type": "boolean"},
        "items": {"type": "array", "maxItems": 64, "items": {"$ref": "#/$defs/LibraryItem"}},
        "items_total": {"type": "integer", "minimum": 0},
        "missing_commands": {"type": "array", "maxItems": 32, "items": {"type": "object", "additionalProperties": false, "required": ["server", "command"], "properties": {"server": {"$ref": "#/$defs/LibraryServerName"}, "command": {"type": "string", "maxLength": 256}}}},
        "credentials_needed": {"type": "array", "maxItems": 32, "items": {"$ref": "#/$defs/EnvName"}},
        "credentials_expire": {"anyOf": [{"type": "null"}, {"type": "integer", "minimum": 0}]}
      }
    },
    "NodeRequest": {
      "$comment": "Adds library-attach, library-detach and library-status, and library_env to run. content says whether the files follow the index.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["kind", "document"], "properties": {"kind": {"const": "configure"}, "document": {"$ref": "#/$defs/Payload"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "document"], "properties": {"kind": {"const": "apply"}, "document": {"$ref": "#/$defs/Payload"}, "script": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Payload"}]}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "argv", "zstd", "library_env"], "properties": {"kind": {"const": "run"}, "argv": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv"}, "pty": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/TerminalSize"}]}, "term": {"type": ["string", "null"]}, "zstd": {"type": "boolean"}, "library_env": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "size"], "properties": {"kind": {"const": "shell"}, "size": {"$ref": "#/$defs/TerminalSize"}, "term": {"type": ["string", "null"]}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "argv"], "properties": {"kind": {"const": "terminal"}, "argv": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "path", "zstd"], "properties": {"kind": {"const": "fetch"}, "path": {"type": "string", "minLength": 1}, "resume": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Sum"}]}, "zstd": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "path", "name", "mode", "force", "zstd"], "properties": {"kind": {"const": "store"}, "path": {"type": "string", "minLength": 1}, "name": {"type": "string", "minLength": 1}, "mode": {"type": "integer", "minimum": 0, "maximum": 511}, "force": {"type": "boolean"}, "zstd": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "index", "content", "dry_run", "force"], "properties": {"kind": {"const": "library-attach"}, "index": {"$ref": "#/$defs/Payload"}, "content": {"type": "boolean"}, "dry_run": {"type": "boolean"}, "force": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "dry_run", "force"], "properties": {"kind": {"const": "library-detach"}, "dry_run": {"type": "boolean"}, "force": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "library-status"}}}
      ]
    },
    "NodeFrame": {
      "$comment": "Adds library, the reply to the three library requests.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "check"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "ready"], "properties": {"kind": {"const": "ready"}, "ready": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "id", "request"], "properties": {"kind": {"const": "start"}, "id": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}, "request": {"$ref": "#/$defs/NodeRequest"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "step"], "properties": {"kind": {"const": "step"}, "step": {"type": "integer", "minimum": 0, "maximum": 65535}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "step-done"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "status"], "properties": {"kind": {"const": "finished"}, "status": {"type": "integer"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "reference"], "properties": {"kind": {"const": "created"}, "reference": {"type": "string", "pattern": "\\S", "not": {"pattern": "[\\u0000-\\u001f\\u007f-\\u009f]"}}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "reason"], "properties": {"kind": {"const": "invalid"}, "reason": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "reason"], "properties": {"kind": {"const": "failed"}, "reason": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "size"], "properties": {"kind": {"const": "resize"}, "size": {"$ref": "#/$defs/TerminalSize"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "cancel"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "drained"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "size", "mode", "offset"], "properties": {"kind": {"const": "file"}, "size": {"type": "integer", "minimum": 0}, "mode": {"type": "integer", "minimum": 0, "maximum": 511}, "offset": {"type": "integer", "minimum": 0}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "sum"], "properties": {"kind": {"const": "sent"}, "sum": {"$ref": "#/$defs/Sum"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "report"], "properties": {"kind": {"const": "library"}, "report": {"$ref": "#/$defs/LibraryReport"}}}
      ]
    },
    "NodeControlRequest": {
      "$comment": "New. JSON payload of CoreFrame::CapabilityControl for capability nodes.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "health"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "library", "packet"], "properties": {"kind": {"const": "library-credentials"}, "library": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}, "packet": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "library-credentials-revoke"}}}
      ]
    },
    "NodeControlReply": {
      "$comment": "New. health keeps the fields of today's reply.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["kind", "capability", "instance", "revision", "status"], "properties": {"kind": {"const": "health"}, "capability": {"const": "nodes"}, "instance": {"const": "default"}, "revision": {"type": "string"}, "status": {"const": "ok"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind"], "properties": {"kind": {"const": "ok"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "reason"], "properties": {"kind": {"const": "invalid"}, "reason": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}}}
      ]
    }
  }
}
```

Additions to `.specs/cli/specs/canonical-types.schema.json`:

```json
{
  "$defs": {
    "LibrarySummary": {
      "$comment": "New. items of kleya library list --json.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "path", "digest", "state"],
      "properties": {
        "name": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"},
        "path": {"type": "string"},
        "digest": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}]},
        "state": {"enum": ["locked", "stale", "unlocked", "invalid"]}
      }
    },
    "LibraryNodeStatus": {
      "$comment": "New. items of kleya library status, attach and detach --json. failed occurs for attach and detach only.",
      "type": "object",
      "additionalProperties": false,
      "required": ["node", "state", "report", "reason"],
      "properties": {
        "node": {"type": "string"},
        "state": {"enum": ["current", "outdated", "drifted", "unknown", "none", "unreachable", "failed"]},
        "report": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryReport"}]},
        "reason": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}]}
      }
    }
  }
}
```

`kleya library show`, `check` and `lock` print a `data` envelope whose fields are the resolved items, notes and differences of their text output. Their types will be added to the `cli` schema with the commands.

---

## Implementation notes

### Order of work

Each step is one pull request that can be tested without the next.

| PR | Content | Tested by |
|---|---|---|
| 1. Model | `node-core::library`: manifest, lock, index and report types, tree and Library digest, validation, the support check, limits and the three schemas. `LibraryName` and `mcp-<name>` in `kleya-core` | Unit and boundary tests, schema checks |
| 2. Adapters | `node-core::library::harness`: one module for each harness, and lossless merge and removal of an entry in TOML and JSONC | Snapshots, round trips of merge and removal |
| 3. Local commands | `kleya library list`, `show`, `check` and `lock`, with path and Git sources and the cache | CLI tests with local bare repositories |
| 4. Attach | `LibraryStore` in `node-daemon`, role `9`, the three requests; `kleya library attach`, `detach`, `status`; the check in `node configure` | Loopback E2E, a stop after each write |
| 5. Launch | `--library`, `--no-library`, `default_library` | `unified_cli` with the fake provider |
| 6. Credentials | `NodeControlRequest`, the memory store, environment of `harness`, `terminal` and `connect`; `kleya library creds`, `--creds` | Loopback E2E, scan of files and logs for a marker value |
| 7. Check with real harnesses | A script in `tools/` that attaches a test Library to a throwaway Linux Node and asks each installed harness for its skills and servers | Run by hand before the merge; results go into this document |

PR 2 depends on 1, PR 3 on 1 and 2, PR 4 on 3, and PRs 5 and 6 on 4. PR 7 should start as soon as 4 is in, because it can change an adapter.

### Code

- [`crates/node-core/src/wire.rs`](../../crates/node-core/src/wire.rs) — `StreamRole` (l. 30), `NodeRequest` (l. 238), `NodeFrame` (l. 381) and their `validate`.
- [`crates/node-core/src/document.rs`](../../crates/node-core/src/document.rs) — reuse `relative`, `validate_argv` and `parse_bounded`. `parse_bounded` rejects duplicate keys.
- [`crates/node-daemon/src/storage.rs`](../../crates/node-daemon/src/storage.rs) — `MachineStore` (l. 158) is the pattern for journal, recovery and rollback. Reuse `beneath`, `atomic_write`, `read_optional` and `remove_durable`. `beneath` already refuses symlinks. Unlike `MachineStore`, the Library must reject an unowned file with equal bytes as well, or a detach would delete it.
- [`crates/node-daemon/src/session.rs`](../../crates/node-daemon/src/session.rs) — `execute` (l. 450) dispatches requests, `receive_payload` (l. 260) reads the index, and `with_machine_store` holds `machine.lock`, which the Library shares. The file part of the stream is read in chunks into the temporary directory, never into memory as a whole. `SessionContext` (l. 129) gets the credential store.
- [`crates/node-daemon/src/process.rs`](../../crates/node-daemon/src/process.rs) — `Settings::resolve` (l. 64) builds the environment. Add the credentials in the callers for `harness`, `terminal` and `shell` only. `run` serves both `exec` and `harness` today, which is why it gets the field `library_env`.
- [`crates/node-daemon/src/bus.rs`](../../crates/node-daemon/src/bus.rs) — `handle_local_control` (l. 131) ignores its payload today and becomes the server of `NodeControlRequest`.
- [`crates/kleya-cli/src/node.rs`](../../crates/kleya-cli/src/node.rs) — `validate_launch_flags` (l. 232) and `finish_launch_bootstrap` (l. 435).
- [`crates/kleya-cli/src/session.rs`](../../crates/kleya-cli/src/session.rs) — `allowed` (l. 82) has a fixed list for each preset and must take the variables for `mcp-<name>` from the Library. Generalize `consent` (l. 286) for the text of a Library. `kleya space creds` keeps refusing `mcp-<name>`.
- [`crates/kleya-core/src/sources.rs`](../../crates/kleya-core/src/sources.rs) — `valid_identity` (l. 124) and `compatible` (l. 162) for `mcp-<name>`, with the rules of `agent`.
- [`crates/kleya-cli/src/space.rs`](../../crates/kleya-cli/src/space.rs) — l. 1383 shows a `CapabilityControl` round trip.

`node-core` needs two parsers that keep formatting. `jsonc-parser` 0.34 is a dependency already and has a `cst` feature for this. `toml_edit` 0.25 is in `Cargo.lock` through `toml` and becomes a direct dependency. Its `Table::insert` drops the comments on a replaced value, which is right for an entry that Kleya owns. Neither adds a network, cloud or mount dependency.

### Sources for harness behaviour

Read on 2026-12-26. The implementer should read them again, because these products change often.

| Subject | Sources |
|---|---|
| Neutral formats | [Agent Skills](https://agentskills.io/specification), [Agent Plugins 1.1.0](https://agent-plugins.org/specification) and its [clients](https://agent-plugins.org/compatible-clients). Claude Code and OpenCode are not on that list |
| Claude Code | [Skills](https://code.claude.com/docs/en/skills), [MCP](https://code.claude.com/docs/en/mcp), [plugin loading](https://code.claude.com/docs/en/plugins/loading). A directory with `.claude-plugin/plugin.json` below `~/.claude/skills/` loads in place. The other user-level location for MCP servers, `~/.claude.json`, also holds state that Claude Code rewrites, so Kleya does not edit it. Managed settings can block such plugins |
| Codex | [Skills](https://learn.chatgpt.com/docs/build-skills), [MCP](https://learn.chatgpt.com/docs/extend/mcp), [configuration](https://learn.chatgpt.com/docs/config-file/config-reference) |
| OpenCode | [Skills](https://opencode.ai/docs/skills/), [MCP servers](https://opencode.ai/docs/mcp-servers/), [configuration](https://opencode.ai/docs/config/). Version 2 has the servers under `mcp.servers`. Its plugins are JavaScript modules and not portable |
| Grok Build | [MCP servers](https://docs.grok.com/build/features/mcp-servers), [skills and plugins](https://docs.grok.com/build/features/skills-plugins-marketplaces). Also reads Claude Code's skills, plugins and MCP servers |
| Cursor CLI | [MCP](https://docs.grok.com/build/agents-window/mcp), [skills](https://docs.grok.com/build/agents-window/skills). Cursor's documentation now redirects to Grok Build. `cursor-agent` is the earlier CLI |
| Antigravity CLI | [Skills](https://antigravity.google/docs/skills), [MCP](https://www.antigravity.google/docs/cli/mcp), [move from Gemini CLI](https://www.antigravity.google/docs/cli/gcli-migration) |
| Gemini CLI | [Replaced by Antigravity CLI](https://geminicli.com/docs/tools/mcp-server/) on 2026-06-18, so it gets no adapter. It reads skills from `~/.agents/skills/` |

`scripts/install-skill.sh` still appends the `using-kleya` skill to `~/.codex/AGENTS.md`, although Codex now reads `~/.agents/skills/`. Correcting that is separate work.

---

## Merge plan

1. Create `.specs/nodes/specs/06-library.md` from its block, with the links adjusted, and add it to `.specs/nodes/README.md` and to the specification map of `AGENTS.md`.
2. Apply the other blocks to the pages named in [Affected spec pages](#affected-spec-pages), and set the date of each to the merge date.
3. Fold [Type changes](#type-changes) into the three schemas, without the `$comment` entries that say "New" or "Adds", and check every `$ref`.
4. Record in the support table and the Decisions of `06-library.md` what the check with real harnesses found. Move the Open questions that are still open there.
5. Set this document to `Merged` with the date, move it to `.specs/changes/merged/` and correct its links.
6. Move its entry in `.specs/README.md` from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- The harnesses behave as their documentation says. No adapter has been tried with an installed harness yet; PR 7 does that.
- Grok Build lets its own `config.toml` win over a server of the same name in Claude Code's plugin directory. Its documentation says so for `~/.claude.json`, and does not mention plugins. Otherwise a Node with both harnesses would start each server twice in Grok Build.
- Cursor CLI, Grok Build and Claude Code have no working directory setting for an MCP server. None is documented, so the wrapper is used.
- `kleya`, `kleyad` and `kleya-noded` have the same revision, so new requests need no negotiation.

**Decisions**

- *Order in a launch.* **The Library comes after the machine settings and before the job.** Conflicts with the settings are found, and a job can start a harness that uses the Library.
- *One Library for each Node.* **No list and no includes.** Merging several sets needs rules for precedence. A shared directory or repository covers the known case.
- *Two kinds of sources.* **Local directories and Git.** Skills and plugins are published in Git repositories. Programs from npm, PyPI or a container registry are pinned in the server's arguments.
- *Credentials over `kleya/core/1`.* **Not over `kleya/node/1`.** The former has the post-quantum key exchange and already carries the credentials of a Space.
- *Reuse exit codes.* **No new code.** `1` already means that a change is in force and a step is left.

**Open questions**

- Should a long-lived API key be accepted for an MCP server? Many vendors issue only keys without an expiry, and the session contract refuses these. *Recommendation:* keep the rule for this change. Use dedicated items with an expiry and rotate them, and decide on an exception for the whole session contract if operators cannot work with it.
- Should Cursor CLI keep its adapter, now that Grok Build succeeds it? *Recommendation:* yes, because it is one small module, and remove it when `cursor-agent` is withdrawn.
- Should credentials be allowed for Antigravity CLI? Its documentation names no placeholder for the environment. *Recommendation:* refuse until PR 7 shows a form that works without a secret on disk.
- Should a lock be signed, so that a Node or a second operator can check who approved it? *Recommendation:* not now. Only the paired controller can attach a Library, and a shared one is protected by the review and signatures of its Git repository.
- Should hooks of plugins be installed? *Recommendation:* not until most supported harnesses run the events of the Agent Plugins format.

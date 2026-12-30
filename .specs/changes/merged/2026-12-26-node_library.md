# Change: Attach a Library of skills, MCP servers and plugins to Nodes

**Status:** Merged · **Merged:** 2026-12-30 · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Target:** nodes, cli

An operator will define a Library once: a directory with a manifest of skills, MCP servers and plugins. `kleya library attach` and `kleya launch --library` will send it to Nodes over `kleya/node/1`. `kleya-noded` will install it at user level for Claude Code, Codex, OpenCode, Grok Build and Antigravity CLI, record what it wrote, and report drift. Secrets of MCP servers come from the presets and stored secrets that programs on Nodes use too, and Kleya will write none of them to the disk of a Node. The operator will be able to approve the keys of named servers in advance.

> **As built.** The canonical pages are [Library of Skills, MCP Servers and Plugins](../../nodes/specs/06-library.md) and [Library on This Machine](../../cli/specs/04-local-library.md). Where a block below differs from them, they are right.

---

## Motivation

Every coding harness has its own place and format for MCP servers, and its own plugin manager. An operator with several Nodes and more than one harness repeats the same setup for each pair, and nothing shows whether two Nodes offer an agent the same tools. `RemoteMachine.files` does not help: it writes only below `.config/`, replaces whole files, and holds 1 MiB of text in total, while most harnesses read other directories and keep the user's own settings in the same file.

Skills and plugins now have vendor-neutral formats that most harnesses read, and the way each harness declares an MCP server differs in syntax more than in meaning. Kleya can therefore take one definition and write the form that each harness expects.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/nodes/specs/06-library.md` | The whole feature: manifest, harness support, bundle, attach, status, credentials and limits |
| [`01-domain-model.md`](../../01-domain-model.md) | Add `LibraryName` |
| [`architecture-principles.md`](../../architecture-principles.md) | Name the new module and user page in the workspace layout |
| [`nodes/README.md`](../../nodes/README.md) | List the new page |
| [`nodes/specs/00-overview.md`](../../nodes/specs/00-overview.md) | Add a goal and a non-goal |
| [`nodes/specs/01-protocol-and-readiness.md`](../../nodes/specs/01-protocol-and-readiness.md) | Add three requests, stream role `9` and the control requests of `kleya-noded` |
| [`nodes/specs/02-machine-and-jobs.md`](../../nodes/specs/02-machine-and-jobs.md) | Refuse a machine document that conflicts with the Library |
| [`nodes/specs/03-process-io-and-terminals.md`](../../nodes/specs/03-process-io-and-terminals.md) | Add the variables of the Library to the environment of programs |
| [`cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md) | Add the `kleya library` group, its commands and exit codes, and `--library` for `kleya creds approve` |
| [`cli/specs/03-provisioning-and-orchestration.md`](../../cli/specs/03-provisioning-and-orchestration.md) | Attach the Library during a launch |
| [`02-cli-surface.md`](../../02-cli-surface.md) | Add `kleya library`, `kleya creds approve --library`, the options of `kleya launch`, JSON output and SIGINT |
| [`03-configuration.md`](../../03-configuration.md) | Add `default_library` |
| [`06-launch-and-connect.md`](../../06-launch-and-connect.md) | Add the Library to the order of a launch |
| [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md) | Add delivery to MCP servers and an approval that fixes the servers |
| [`08-testing.md`](../../08-testing.md) | Add coverage |
| [`canonical-types.schema.json`](../../canonical-types.schema.json), [`nodes`](../../nodes/specs/canonical-types.schema.json) and [`cli`](../../cli/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

Each pull request changes the user documentation of what it adds: a new `docs/library.md`, [`docs/README.md`](../../../docs/README.md), [`docs/nodes.md`](../../../docs/nodes.md), [`docs/cli-reference.md`](../../../docs/cli-reference.md), [`docs/configuration.md`](../../../docs/configuration.md), [`docs/credentials.md`](../../../docs/credentials.md), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md), [`skills/using-kleya/`](../../../skills/using-kleya/SKILL.md) with its `evals/evals.json`, and the specification map of [`AGENTS.md`](../../../AGENTS.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/nodes/specs/06-library.md` (Add, new page)

> # 06 — Library of Skills, MCP Servers and Plugins
>
> **Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** nodes
>
> A **Library** is a named set of skills, MCP servers and plugins that an operator defines once and attaches to Nodes. `kleya` validates and packs it, and `kleya-noded` installs it for every supported coding harness. The types are in [`canonical-types.schema.json`](../../nodes/specs/canonical-types.schema.json).
>
> ---
>
> ## Manifest
>
> A Library is a directory with a `library.toml` and its contents. A `<LIBRARY>` argument that contains `/` is the path of such a directory. Any other is a name and means `~/.config/kleya/libraries/<name>/`, whose manifest must carry the same `name`.
>
> ```toml
> version = 1
> name = "team"
> # Optional. Default: every harness in "Supported harnesses".
> harnesses = ["claude-code", "codex", "opencode", "grok"]
>
> [skills.review]                         # one skill, or a directory of skills
> path = "skills/review"
>
> [mcp.docs]                              # Streamable HTTP
> url = "https://mcp.example.com/docs"
> headers = { X-Tenant = "public" }
> bearer = { credential = "docs" }
>
> [mcp.issues]                            # stdio
> command = "npx"
> args = ["-y", "@example/issues-mcp@2.1.0"]
> env = { LOG_LEVEL = "warn", ISSUES_TOKEN = { credential = "github" } }
>
> [plugins.deploy]                        # an Agent Plugins package
> path = "plugins/deploy"
> omit = ["hooks"]
>
> [plugins.deploy.mcp.deployment-api]     # settings for one server of the plugin
> bearer = { credential = "deploy" }
> ```
>
> | Item | Meaning |
> |---|---|
> | `[skills.<label>]` | `path` is a directory with a `SKILL.md`, or one whose immediate children all have one. A loose file beside these children is not sent, and `check` names it. The skill's `name` decides where it is installed; the label only names the entry |
> | `[mcp.<name>]` | One MCP server: either `command` with `args`, `env` and `cwd`, or `url` with `headers` and `bearer`. A `command` is a name or an absolute path. `cwd` is a directory below the home directory of the Node. Without it, the harness decides |
> | `[plugins.<label>]` | `path` is a directory with a `plugin.json` |
> | `[plugins.<label>.mcp.<server>]` | Adds credentials, `harnesses` or `floating` to a server of the plugin. A name that the plugin does not have, or a variable or header that it already sets, is an error |
> | `harnesses` on a server | Limits this server to some of the Library's harnesses. Any other harness is an error |
>
> `library.toml` rejects unknown fields and duplicate keys. Two items that would install a skill or a server of the same name are an error. The name `kleya-library` is reserved.
>
> **Literals.** A literal in `command`, `args`, `env`, `cwd`, `url` or `headers` that contains `{{`, `{env:`, `{file:`, or a `$` followed by `{`, `_` or a letter is refused, because some harnesses expand it and others do not. In the files of a plugin, `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are allowed. Literals contain no control characters. A `url` has no user name, password or fragment, and `http://` is accepted for a loopback host only.
>
> ## Contents
>
> All contents are files below the Library directory. To use a skill or plugin from a Git repository, the operator puts it there, as a copy, a subtree or a submodule. Kleya fetches nothing.
>
> - The Library directory and everything that is read from it belongs to the operator or `root` and is not writable by group or others.
> - A Library inside the mountpoint of a mounted Space, or around one, is refused, after links in its path are resolved, because every host that can write to the Space could change what the operator's other Nodes run. Any NFS file system from a loopback address or, on macOS, from a Unix socket counts as a Space. The path as it was given is checked before its links are resolved too, so this also holds if the daemon of the Space does not answer.
> - Symlinks and special files are refused. Paths are printable ASCII without `\`, and no two paths of one directory differ only by case. `.git` and `.DS_Store` are left out at every level, before any other rule applies.
>
> **Skills** follow the Agent Skills specification: `name` is 1–64 characters of `a-z`, `0-9` and single inner hyphens, and `description` is 1–1,024 characters. The frontmatter is a YAML mapping without duplicate or merge (`<<`) keys. Harnesses have different parsers, so it is also refused if two of them could find a different end or different fields: it begins and ends with a line `---`, has line feeds only, no control character, and no other line that begins with `---` or `...`. A skill may contain more than instructions, so these are refused, although some harness accepts them:
>
> | In a skill | Reason |
> |---|---|
> | Any file or directory whose name begins with `.` | With a `.claude-plugin/plugin.json`, Claude Code loads the skill as a plugin and runs its hooks and MCP servers at the start of a session, without a question |
> | The frontmatter field `hooks` | Claude Code runs these commands |
>
> `kleya library check` names every other frontmatter field that the specification does not have, every `allowed-tools`, every body that contains `` !` `` or a block that begins with `` ```! `` (commands that Claude Code runs when it loads the skill), every `agents/openai.yaml` at any depth (which can declare MCP servers to Codex), and every further `SKILL.md` deeper in a skill, which must pass the same rules because some harnesses search every depth. These are accepted, because they take effect only once the skill is used.
>
> ## Neutral plugin
>
> A plugin is a package in the vendor-neutral Agent Plugins 1.x format: a `plugin.json` at its root, with `skills/<name>/SKILL.md` and `mcp.json` in their fixed places. Kleya does not install it through the plugin manager of any harness. It takes the parts that every supported harness can use, skills and MCP servers, and installs them like the Library's own.
>
> | Part of the package | Treatment |
> |---|---|
> | `skills/` | Each skill is installed under its own name, which must be that of its directory, by the same rules as above |
> | `mcp.json`, `stdio` and `streamable-http` | Each server is installed under its own name, which must be a `LibraryServerName` |
> | `${PLUGIN_ROOT}`, `${PLUGIN_DATA}` | Replaced by absolute paths on the Node in `args`, `env` and `cwd`, and set in the environment of the plugin's stdio servers |
> | `mcp.json`, `sse` | No common support. Refused unless `omit` lists `mcp.<server>` |
> | `hooks.json` | No common support. Refused unless `omit` lists `hooks`; then it is not sent |
> | A field `extensions` in `plugin.json` or of a server in `mcp.json`, or a root directory with a `.` in its name | Belongs to one client. Refused unless `omit` lists `extensions`; then the directory is not sent, and the field has no effect. The message names the first file of the directory that is the reason |
> | A root directory with a `.` in its name that has only `marketplace.json` files, such as `.agents/plugins/marketplace.json` | A list of plugins for the marketplace of one harness, which nothing on a Node needs. Not sent, also without `omit`, and `kleya library check` says so. It counts as a list only if it is JSON with an array `plugins` whose entries have only fields that describe a plugin or say where it is, such as `name`, `source`, `policy` and `category`. Any other field, such as `hooks`, `themes` or one that Kleya does not know, could add a part to a plugin |
> | Any other entry at the root | Sent with the package. `kleya library check` names it |
>
> `mcp.<server>` in `omit` leaves out a server of any transport. An `omit` entry that matches nothing is an error. A package with only a client-specific manifest, such as `.claude-plugin/plugin.json`, is not a neutral plugin. Its `skills/` directory can be used as a `[skills.<label>]` path, and its MCP servers are declared in `library.toml`.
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
> | `antigravity` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.gemini/config/mcp_config.json` |
>
> `~/.agents/skills/` is written for every Library. Any other harness that reads this shared location gets the skills too, but no MCP servers, and `kleya library check` states this limit. Only the user-level configuration is written. A project's own configuration is never touched, and where a harness lets a project override the user level, it still does.
>
> | Harness | stdio server | Streamable HTTP server | Header with a credential |
> |---|---|---|---|
> | `claude-code` | `type = "stdio"`, `command`, `args`, `env` | `type = "http"`, `url`, `headers` | `${V:-}` |
> | `codex` | `command`, `args`, `env`, `env_vars` | `url`, `http_headers`, `env_http_headers` | `V` in `env_http_headers` |
> | `opencode` | `type = "local"`, `command` (with the arguments), `environment` | `type = "remote"`, `url`, `headers`, and `oauth = false` if there is a credential | `{env:V}` |
> | `grok` | `command`, `args`, `env` | `url`, `headers` | `${V:-}` |
> | `antigravity` | `command`, `args`, `env` | `serverUrl`, `headers` | Refused |
>
> `V` is a [variable of the Library](../../nodes/specs/06-library.md#credentials-for-mcp-servers). *Refused* means that validation fails, on the operator's machine and before any Node is contacted, until the server's `harnesses` leaves that harness out. Nothing is dropped without an entry in the manifest that says so.
>
> **Launcher.** A stdio server with a credential or a `cwd` is started through `/bin/sh -c <script> sh [<cwd>] <command> <args>…`, in the same form for every harness:
>
> ```sh
> if printenv V >/dev/null; then export NAME="$(printenv V)"; fi; # once for each credential
> cd "$1" && shift && exec "$@"                                   # without cwd: exec "$@"
> ```
>
> The script never contains `$V`, because Grok Build replaces that by the value before the shell sees it. The secret would then appear in the process list and be run as shell text. The comments above are not part of the script. For `codex`, `env_vars` lists each `V`, since Codex passes no other variables on. A plugin's command that begins with `./` becomes an absolute path. Its `cwd` is the plugin's root unless its `mcp.json` names another directory below the root or below `${PLUGIN_DATA}`.
>
> ## Bundle and digest
>
> `kleya` packs the Library into one **bundle**: the length of the index as four bytes, big-endian, the index (`LibraryIndex` as canonical JSON), and the bytes of each file in the order of the index. The **Library digest** is the BLAKE3 digest of the bundle. It covers every skill, plugin file and server definition, so two Nodes with the same digest were given the same Library. File times, owners and `library.toml` itself are not part of it.
>
> The index lists each file with its path, size and executable bit. An optional field that is empty or `false` is left out of it, and a Node refuses an index that is not in this one form. Its paths are `skills/<name>/…` and `plugins/<label>/…`.
>
> A server's command often fetches a program when it starts. The program must then be pinned in `args`, or Nodes with one digest could run different programs:
>
> | Command | Requirement |
> |---|---|
> | `npx`, `bunx`, `pnpm dlx` | The package has an exact version (`name@1.2.3`) |
> | `uvx`, `pipx run` | The package has an exact version (`name==1.2.3` or `name@1.2.3`) |
> | `docker run`, `podman run` | An argument ends with an image digest (`@sha256:` and 64 hexadecimal digits) |
>
> The package is the value of each `--package`, `-p`, `--from` or `--spec` before the first other argument that does not begin with `-`, or if there is none, that argument. What follows belongs to the program. An option of `pnpm`, `pipx`, `docker` or `podman` can have a value before the subcommand. Each package must be pinned, so `uvx -p 3.12 …`, where `-p` names a Python version, needs `floating`. If Kleya finds no pinned package this way, the server is refused unless it sets `floating = true`, which `check` shows. This prevents accidents. It does not see through a shell script or another launcher, and an exact version does not pin the dependencies of a package. For identical bytes, a plugin contains the server and starts it as `./bin/<name>`.
>
> ## Attach
>
> A Node has at most one Library. Attaching another replaces it. `kleya` sends the bundle on a `LIBRARY` stream. `kleya-noded` reads all of it, checks its size and digest, and applies the rules for index, literals, paths and skills again. Then it takes the lock that also protects the machine settings:
>
> 1. Finish an [interrupted change](../../nodes/specs/06-library.md#interrupted-changes).
> 2. Render every adapter, and compare the result with the ownership record and the files on disk. Stop here with a report for `--dry-run`, for a conflict, or if nothing differs.
> 3. Unpack the bundle into a private temporary directory and rename it to `<state_dir>/library/<digest>/`.
> 4. Write the intended ownership record to `pending-library.json`, then each file and configuration file by an atomic rename, remove owned items that the new Library does not have, and write `library.json`. Remove the journal.
> 5. Remove all stored contents except those of this digest and the one before it, which running servers may still use.
> 6. Look up the command of each stdio server.
>
> Files get mode `0600`, or `0700` if executable, and new directories `0700`. A configuration file that exists keeps its mode.
>
> ### Ownership
>
> `library.json` records what Kleya wrote:
>
> - *Files* of a skill or of the plugin directory for `claude-code`, each with its digest and mode. They are copies, because not every harness documents that it follows symlinks. A file that Kleya did not write, such as a cache of a script, is neither a change nor removed.
> - *Entries*, one for each server in a file that also holds the user's settings, with the value of each field that Kleya wrote. Harnesses keep approvals and switches in the same entry. Fields that Kleya did not write are kept by an update and are not a change. If the entry is removed, they go with it.
> - *Containers*: directories, configuration files and parent tables that Kleya created. `detach` removes them if they are empty.
>
> Merging changes only the entry. All other values and comments stay, in their order, and a merge whose result has another value anywhere else is not written. A file keeps its BOM and line endings. JSON objects on one line that hold the entry get a line for each property, and a last TOML line without an end gets one. A comment that somebody put above an entry of Kleya stays when the entry goes. So does one above a field that gets a new value. A comment inside an entry goes with the entry, and one above a field goes with that field when the Library drops it. If the user gives `opencode.json` its other name, Kleya follows, also when it completes or undoes a change that was stopped. A harness may write its configuration file at the same time. `kleya-noded` therefore reads the file again right before the rename and starts the merge again if it changed, at most `LIBRARY_MERGE_ATTEMPTS_MAX` times, and then fails with `Failed`. A write that falls between this last look and the rename is lost, and a harness that writes back an old copy removes the entry, which `status` then reports. Neither can be prevented without a lock that the harnesses share.
>
> ### Conflicts
>
> A conflict refuses the whole attach, and nothing is changed:
>
> | Situation | With `--force` |
> |---|---|
> | A file or a server entry that Kleya would write exists, and Kleya did not write it, even if it is equal. So does a field that Kleya now needs in an entry of its own, or a server of the same name directly under `mcp` of OpenCode (`exists`) | Refused |
> | A configuration file does not parse or has duplicate keys (`syntax`), is larger than `LIBRARY_CONFIG_BYTES_MAX` or would become so (`size`), or has something other than a table where the servers belong (`shape`). A TOML file has mixed line endings or scattered dotted keys, which cannot be written back unchanged (`layout`). OpenCode has both `opencode.json` and `opencode.jsonc` (`ambiguous`) | Refused |
> | `RemoteMachine.files` manages the file, its other name or something on the way to it, or `env` sets `HOME`, or for a harness of the Library `XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `GROK_HOME` (`machine`). Names that differ only by case count as one file, as on most Macs | Refused |
> | A path leads through a symlink or to something other than a regular file (`path`), or the file belongs to another user (`owner`) | Refused |
> | Something that Kleya wrote was changed or removed since, also the stored contents | Overwritten |
>
> The report gives the word in brackets as the `cause` of the conflict.
>
> `kleya node configure` refuses a machine document that would cause the third conflict. Otherwise the machine settings and the Library do not depend on each other, and configuring one keeps the other.
>
> ### Interrupted changes
>
> If a write fails, `kleya-noded` puts back what the ownership record of the previous state says, from the stored contents, and answers with `Failed`. If it stops in the middle, the next request of any kind first carries the pending change out, or puts the previous state back if that fails. An item that by then is neither in the old nor in the new state was edited by someone else. It is left as it is, and `status` reports it as `modified`. A detach that meets such an item is undone. The journal has the digests of what `--force` was going to overwrite, so that this can be completed too, and never the text. A rollback merges entries and never restores a whole configuration file. If recovery fails, the journal stays. Library requests then answer with `Failed` until it succeeds, and all other requests go on. `kleya node configure` also fails while the record cannot be read, because nothing could tell whether the settings conflict. If only the stored contents are gone, the variables of every harness count.
>
> ### Detach
>
> Kleya removes the files and entries that it owns, then the containers that are empty, then the stored contents, plugin data and credentials. If an owned item was modified, `detach` removes nothing and names it. `--force` removes modified items as well. An item that is already gone is no obstacle, and a Node without a Library is a success.
>
> A plugin's `${PLUGIN_DATA}` is `<state_dir>/library/data/<label>/`. It survives an update and is deleted when the plugin leaves the Library. A running harness keeps the servers that it started. Most harnesses read a changed Library only when they start.
>
> ## Status and drift
>
> `library-status` compares the disk with the ownership record and changes nothing except to finish an interrupted change. `kleya library status` compares the digest of the Node with the Library on the operator's machine: the one that is named, or else the one in `~/.config/kleya/libraries/` with the name that the Node reports.
>
> | State | Meaning |
> |---|---|
> | `drifted` | An item was changed or removed on the Node |
> | `outdated` | The Node has another digest or another Library, or a newer `kleya-noded` would write it differently |
> | `current` | The Node has this digest, and every item is as written |
> | `unknown` | The Node has a Library that this machine does not have, or whose copy here is invalid |
> | `none` | No Library is attached |
> | `unreachable` | The Node did not answer within `LIBRARY_STATUS_TIMEOUT_SECONDS` |
>
> The first state that applies counts. The report names at most `LIBRARY_REPORT_ITEMS_MAX` items and gives the total. Status detects accidents and edits. It does not prove anything about a Node whose user account is hostile, because the harness runs under the same account as `kleya-noded`. It also does not say whether a harness has loaded or switched off a server.
>
> ## Credentials for MCP servers
>
> `library.toml` never holds a secret. It names one in `credential`: a [secret that the operator has stored](../../11-credentials-and-sso.md), or a preset. `variable` selects one of the values of `aws` and `azure`, and is an error for any other name, which stands for one value. `agent` and `git` are refused. A literal value is refused for the headers `Authorization`, `Proxy-Authorization` and `Cookie`, and for any header, environment variable or URL query parameter whose last words are `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `PRIVATE_KEY`, in any case and with `-` or `_` between words. `args` are not checked. They show in the process list and must not hold a secret. An error about a credential does not repeat what was given, because that can be the secret itself.
>
> `kleya library creds sync LIBRARY --node HANDLE` runs the `describe` step for each name, asks for consent on the terminal, and runs `issue`. It sends the packet to `kleya-noded` in `CoreFrame::CapabilityControl` over `kleya/core/1`, which has a post-quantum key exchange. It reads the Library once, and the questions, the check of an approval and the digest in the packet all come from what it read. Before the first question, it lists the Node, each server with its command or URL, and the name of the secret that it gets. The question about a preset such as `github` names its servers too. A command or URL of more than 256 characters is cut, and the line says that `kleya library check` shows all of it. The expiry is known only after `issue` and is printed at the end.
>
> A stored secret follows [its rules](../../11-credentials-and-sso.md): the sources and their order, the one question for all of them, all or nothing, the steps of a delivery, `--ttl-hours`, and the list of deliveries, with one entry for each variable and the end of the copy. The variable with which it was stored does not matter here. The question names every server that gets a secret, with its URL or command as the Library has it now:
>
> ```text
> Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
>   docs    9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
>   deploy  51be07d3c9a8f264  for deployment-api (./bin/deployment-api)
> Send them to node 'dev' (i-0123456789abcdef0) for these servers, until 2026-12-27 18:30 UTC? [y/N]
> ```
>
> All values of a packet are wiped at the earliest of their ends. For a stored secret, `creds sync` and `kleya library status` therefore show when the copy ends, not the secret.
>
> **Approval in advance.** `kleya creds approve NAME... --library LIBRARY [--hours HOURS]` allows `creds sync` to send stored secrets without a question, like [any approval](../../11-credentials-and-sso.md) and with the same limits, but to the servers that the Library now has for each name. The question lists them as above. The approval keeps the name of each server and a digest of its whole definition: command, arguments, environment, directory, URL, headers, credentials and harnesses, and for a server of a plugin also all files of the plugin.
>
> - At `creds sync`, every server that would get the secret has to be in the approval with the same digest. If one is new or has changed, the secret is not covered: on a terminal `creds sync` asks, and otherwise it sends nothing and exits `10` with the name of the server and the `approve` command. A Library that has changed in other places, or has fewer servers, does not matter.
> - If the Node reports a modified or missing item of its Library, no approval covers a server there, and the same follows. The harness could start or call another server than the one that was approved.
> - After the servers, the question names what their lines do not show: variables and headers without a credential, the directory, the files of the plugin and a program without an exact version.
> - There is still one approval for each name. With `--library` it covers these servers and nothing else, and without it programs and no server. A new one replaces the earlier one. An operator who needs a value in both ways, or for two Libraries, stores it under two names.
> - A name that the Library does not use, or an invalid Library, is refused (`2`). So is a preset that is issued anew, such as `github`. A Library that needs one of those is delivered with a person at the terminal.
> - The digest does not cover a program that is on the Node already, one that a package registry delivers, or a file of a skill that an argument names. A skill or another server of a changed Library runs as the same user and can read the key of an approved server. The approval therefore prevents that a changed entry redirects a key. It is no protection from an author whose skills or servers the operator installs.
>
> **On the Node:**
>
> - `kleya-noded` keeps the values in memory only and wipes them at expiry, on `creds revoke`, on detach, when another digest is attached, when a change of the Library is not completed, and when it stops. A revocation also counts for a packet that came before it and still waits. No request returns them. The end of the copy does not end a stored secret at its issuer, and `creds revoke` says so.
> - The packet names the Library digest. `kleya-noded` refuses it if it has another one, so a changed server does not receive a secret that was meant for an earlier one.
> - Each value has a variable of its own: `KLEYA_MCP_<SERVER>__<NAME>`, in upper case with `_` for `-`, where `<NAME>` is the environment variable or header of the server. `bearer` is the header `Authorization`, with `Bearer ` in the value. `kleya-noded` refuses any other name in this packet. Two names of one server that give the same variable are refused. Values with control characters are refused, and for a header also values with `"`, `\`, `$` or `{`: OpenCode 1 puts the value into the text of its JSON file before it parses that, so a value could add a server with a command, and Claude Code expands `${NAME}` in the value once more. Both `kleya` and `kleya-noded` check this. Values for `env` have no such limit, because the launcher passes them on.
> - These variables are set for programs started with `kleya node harness`, `kleya node terminal` and the shell of `kleya connect`. `kleya node exec` and jobs do not get them. A `--preset` of the same command sets its own variables beside them. No other name is set, so a harness, `gh` or `git` does not take a secret of a server for its own login.
> - If somebody runs `kleya` in such a harness or shell and it starts `kleyad` or `kleya-spaced`, they do not get these variables, because they outlive the program.
> - Files hold only the name of the variable. A server without its value starts without it, and `status` names what is missing.
>
> A program gets the values that are present when it starts. After an expiry, the operator runs `creds sync` and restarts the harness. A process in the background, such as a terminal multiplexer, keeps its old values. So does the background service of OpenCode 2, which starts the servers and outlives the harness: `opencode service stop` ends it.
>
> ## What a hostile party can do
>
> | Party | Can | Cannot |
> |---|---|---|
> | An MCP server, a skill's script or an agent on the Node | Read every value delivered to that Node, also from the environment of a harness or from the memory of `kleya-noded`, replace or wipe them through the control socket, and change the installed files. All of these run as one user | Reach another Node, or the operator's keyring, through the Library |
> | A hostile Node | Keep the values, use them until they expire or, for a stored secret, until its issuer ends it, and report any state | Change the Library, or get a secret without the operator's consent |
> | The author of a skill or plugin that the operator adds | Run code on every Node that has the Library, once an agent uses the skill or a harness starts the server | Hide a hook, a server or a client-specific plugin from `check` and the refusals above |
> | Someone with a stolen grant or token | Use it until its issuer ends it | Get more than its scope |
>
> A credential must therefore be limited in scope, and in time where its issuer allows that. For a stored secret, the scope is the only limit on a Node that is not trusted any more: the operator ends it at its issuer. That a job or `kleya node exec` does not get the values prevents accidents and is no protection. `kleya node revoke` cannot take values back from a Node that ignores it, and does not end a secret.
>
> ## Missing programs
>
> Kleya installs no harness and no runtime. After an attach and for each status, `kleya-noded` looks up the command of every stdio server on the `PATH` that harnesses get. A server whose command is missing or not executable is reported. The Library stays attached, because a job or the operator may add the program later.
>
> ## Outside the scope
>
> - Hooks, subagents, commands, rules, output styles, language servers and every other harness setting.
> - Project-level configuration, and configuration that belongs to `root`.
> - Installing harnesses, runtimes or MCP servers, and running a registry or marketplace.
> - Fetching skills or plugins from Git, npm or an OCI registry.
> - OAuth logins of remote MCP servers. The harness runs them, and its tokens stay in its own files on the Node.
> - Several Libraries on one Node, and a Library that includes another.
> - Sending a Library through a Space.
>
> ## Limits
>
> | Constant | Value | Purpose |
> |---|---|---|
> | `LIBRARY_BUNDLE_BYTES_MAX` | `16_777_216` | Bundle, which is held in memory (16 MiB) |
> | `LIBRARY_INDEX_BYTES_MAX` | `1_048_576` | Index in the bundle |
> | `LIBRARY_FILES_MAX` | `4_096` | Files in one Library |
> | `LIBRARY_ENTRIES_MAX` | `16_384` | Files and directories that `kleya` looks at to pack one Library, with those that it leaves out |
> | `LIBRARY_PATH_BYTES_MAX` | `256` | Path of a file in the index |
> | `LIBRARY_MANIFEST_BYTES_MAX` | `262_144` | `library.toml`, `plugin.json` and `mcp.json`, each |
> | `LIBRARY_FRONTMATTER_BYTES_MAX` | `65_536` | Frontmatter of a `SKILL.md` |
> | `LIBRARY_SKILLS_MAX` | `128` | Skills, including those of plugins |
> | `LIBRARY_SERVERS_MAX` | `32` | MCP servers, including those of plugins |
> | `LIBRARY_PLUGINS_MAX` | `32` | Plugins |
> | `LIBRARY_CREDENTIAL_VALUES_MAX` | `32` | Variables in one packet, and credentials in one Library |
> | `LIBRARY_CONTROL_BYTES_MAX` | `32_768` | Serialized `NodeControlRequest`; fits `IPC_FRAME_BYTES_MAX` after base64 |
> | `LIBRARY_CONTROL_LOCK_SECONDS` | `5` | Longest wait of `library-credentials` for a change of the Library, before it is refused |
> | `LIBRARY_CREDENTIALS_LOOK_SECONDS` | `60` | Time between two looks of `kleya-noded` at the clock, because a machine that slept has no timer that knows |
> | `LIBRARY_CONFIG_BYTES_MAX` | `1_048_576` | Harness configuration file that Kleya edits, before and after, and each file that an adapter generates |
> | `LIBRARY_RECORD_BYTES_MAX` | `67_108_864` | `library.json` and `pending-library.json`, each |
> | `LIBRARY_CHANGE_TIMEOUT_SECONDS` | `300` | Longest wait of `kleya` for one Node in `attach` and `detach` |
> | `LIBRARY_REPORT_ITEMS_MAX` | `64` | Items named in one report |
> | `LIBRARY_MERGE_ATTEMPTS_MAX` | `4` | Attempts to merge into a file that changes |
> | `LIBRARY_STATUS_NODES_MAX` | `8` | Nodes that one `status` asks at a time |
> | `LIBRARY_STATUS_TIMEOUT_SECONDS` | `10` | Limit for each Node in `status` |
>
> Stored secrets and approvals have the limits of the [credentials page](../../11-credentials-and-sso.md). All values of one packet also have to fit `LIBRARY_CONTROL_BYTES_MAX`. `kleya` checks that after the questions and before it sends anything, and exits `2`.
>
> A Library above a limit is `ConfigInvalid` (2), on the operator's machine and in the answer of a Node. Compile-time assertions: `LIBRARY_INDEX_BYTES_MAX < LIBRARY_BUNDLE_BYTES_MAX`, and `LIBRARY_CONTROL_BYTES_MAX.div_ceil(3) * 4 + 16_384 < IPC_FRAME_BYTES_MAX`, which leaves 16 KiB for the bus request around it.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The harnesses read the user-level locations listed under [Supported harnesses](../../nodes/specs/06-library.md#supported-harnesses).
> - The harness runs as the development user, with the home directory that `kleya-noded` uses. The Node has `/bin/sh` and `printenv`.
>
> **Decisions**
>
> - *One format for all harnesses.* **Skills in the Agent Skills format, plugins in the Agent Plugins format, and MCP servers in Kleya's own table.** The first two are published, vendor-neutral formats. No such format covers credentials for MCP servers.
> - *Take plugins apart.* **Install the skills and servers of a plugin, not the plugin.** Harnesses differ in how they install plugins and in what they load from them, while all of them load skills and MCP servers.
> - *Built-in adapters.* **Pure functions in `node-core`, not data files or a third plugin tier.** The harnesses differ in format, placeholders and file ownership, which a table does not cover, and a separate process would get write access to the home directory for little gain.
> - *An adapter needs a check with the real program.* **No harness is listed before its adapter has started a stdio and an HTTP server in it.** Documentation left out behavior that decides whether a secret leaks.
> - *No adapter for the older Cursor CLI.* **Its users get the skills.** Its vendor calls `cursor-agent` the legacy CLI and names Grok Build as the successor, which has an adapter.
> - *Fail instead of dropping.* **Validation refuses what a selected harness cannot express.** The operator records an exception in the manifest, where a reviewer sees it.
> - *Local files only.* **No Git sources, no lock file and no cache.** The digest already ties a Node to exact bytes. A lock file beside the contents could be changed by whoever changes the contents, and Git shows the difference to a reviewer.
> - *Not from a mounted Space.* **Refuse it.** A Node with write access could otherwise reach every other Node of the operator.
> - *One bundle of 16 MiB.* **Send all of it on each attach.** A typical set of skills is below 1 MiB, and one payload with one digest needs no partial states. Larger programs come from a package registry or `kleya node copy`.
> - *Push over `kleya/node/1`.* **Not through a Space.** Every Node has this path.
> - *Separate from `RemoteMachine`.* **Own store, journal and requests.** `RemoteMachine` replaces whole files below `.config/`, while a Library writes outside it and merges into files of the user.
> - *No replacement of the user's items.* **`--force` covers only what Kleya wrote.** An operator can rename an item in the Library, but Kleya cannot restore a lost one.
> - *Own fields, not whole entries.* **A field that a harness adds is no drift.** Codex, for example, stores tool approvals in the entry of the server.
> - *Credentials as environment variables.* **Not a Kleya process between the harness and its servers.** Such a process could give each server only its own secret, but it would have to carry HTTP for remote servers and run for as long as the harness, and programs of the same user could still read its memory.
> - *Secrets of servers.* **The same names, sources and rules as for programs.** An operator stores a key once and in one way. What is different is who receives it: servers that the Library names, under variables that nothing else reads.
> - *No variable in the reference.* **Only `aws` and `azure` need one.** Any other name stands for one value, and the server's own field says where it goes.
> - *One kind of approval.* **The same command, file and rules, and with `--library` a list of servers in it.** The list is the only difference that the operator asked for.
> - *What an approval fixes.* **The whole definition of each server.** A URL or command alone would leave out an argument or a variable that sends the key elsewhere. The digest of the whole Library would end the approval with each edit of a skill.
> - *Copies, not symlinks.* **Each skill is written twice if `claude-code` is selected.** Only some harnesses document that they follow symlinks.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/01-domain-model.md` → Identifiers and names (Add)

> | `LibraryName` | `^[a-z][a-z0-9-]{0,31}$`, not `kleya-library` | 32 | [model/primitives.rs](../../../crates/kleya-core/src/model/primitives.rs) |

### `.specs/architecture-principles.md` → Workspace layout (Add)

In the tree, below `src/session.rs` of `kleya-cli` and below `nodes.md` of `docs`:

> ```text
> │       ├── src/library.rs           # library check / attach / detach / status / creds flows
> │   ├── library.md                   # skills, MCP servers and plugins on Nodes
> ```

### `.specs/nodes/README.md` → page table (Add)

> | [`specs/06-library.md`](../../nodes/specs/06-library.md) | Library of skills, MCP servers and plugins: manifest, harness support, bundle, attach, drift and MCP credentials |

### `.specs/nodes/specs/00-overview.md` → Goals and Non-goals (Add)

Goal 6:

> 6. Give every coding harness on every chosen Node the same skills and MCP servers from one definition (see [`06-library.md`](../../nodes/specs/06-library.md)).

Non-goals:

> - Installing coding harnesses or the runtimes of MCP servers, and managing other settings of a harness than its skills and MCP servers.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Stream roles and control framing (Modify)

Current text:

> (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, or `store`)

Becomes:

> (carrying `NodeRequest` payloads: `configure`, `apply`, `run`, `shell`, `terminal`, `fetch`, `store`, `library-attach`, `library-detach`, or `library-status`)

Add to the role table:

> | `9` (`LIBRARY`) | Controller → Node | Library bundle (`<= 16 MiB`) |

Add after the role table:

> A `library-*` request is answered with `NodeFrame::Library`, which carries a `LibraryReport`, or with `Invalid` or `Failed`. `Invalid` means that the bundle breaks a rule or does not match its size or digest. A request that is refused because of conflicts or changed items gets a `Library` frame with the outcome `refused`, which names them in the state `conflict`, `modified` or `missing`. After a `Library` frame of any outcome, the session can take another request. `library_env` in `run` adds the [credentials of the Library](../../nodes/specs/06-library.md) to the environment of the program. `kleya node harness` sets it, and so does `kleya launch --connect --space` for its shell. `kleya node exec` does not, and leaves the field out, so that it still works with a `kleya-noded` that does not know it. `shell` and `terminal` always add them.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

> only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, or `STORE`); `Fetch` changes nothing on the Node and is never recorded as begun, while `Terminal` carries no controller stream and begins on read.

Becomes:

> only when its first controller stream arrives (`MACHINE`, `JOB`, `INPUT`, `STORE`, or `LIBRARY`); `Fetch` and `library-status` start nothing on the Node and are never recorded as begun, while `Terminal` and `library-detach` carry no controller stream and begin on read.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Add)

> ## Control socket
>
> `<run>/caps/nodes/default.sock` accepts one `NodeControlRequest` for each connection and answers with a `NodeControlReply`. The paired controller reaches it with `CoreFrame::CapabilityControl` over `kleya/core/1`. Every process of the same user on the Node can connect to it as well, and `kleya-noded` cannot tell them apart. `health` returns the revision. `library-credentials` stores the values for the attached Library digest and replaces all earlier ones. `library-credentials-revoke` wipes them, and is `ok` if there are none. No request returns a value. A request that is not valid gets `invalid`, and its reason quotes nothing from the request.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Machine settings (`RemoteMachine`) (Add)

Append to the paragraph:

> A document that manages a file into which the [Library](../../nodes/specs/06-library.md) of the Node has written, or that moves the configuration directory of one of its harnesses, is refused before anything is changed. The Library is not part of `RemoteMachine` and stays attached when settings are replaced.

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Environment of programs (Modify)

[Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds this section with a table of all variables that a program gets. A row between "`RemoteMachine.env`, then `RemoteJob.env`" and "Secrets of the command":

> | [Library](../../nodes/specs/06-library.md) | `KLEYA_MCP_<SERVER>__<NAME>` for each credential that the Node has now, in programs of `kleya node harness`, `kleya node terminal` and `kleya connect` only |

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

Add to the table:

> | **Library (local)** | `kleya library check` | No | None |
> | **Library (Nodes)** | `kleya library attach\|detach\|status\|creds` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |

In the row **Stored secrets**, which [Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds, `kleya creds approve` also takes `--library`.

### `.specs/cli/specs/01-command-tree.md` → Library (Add)

> ## Library
>
> ```text
> kleya library check <LIBRARY> [--json]
> kleya library attach <LIBRARY> --node HANDLE... [--dry-run] [--force] [--json]
> kleya library detach --node HANDLE... [--dry-run] [--force] [--json]
> kleya library status [<LIBRARY>] [--node HANDLE...] [--json]
> kleya library creds sync <LIBRARY> --node HANDLE [--ttl-hours HOURS]
> kleya library creds revoke --node HANDLE
> ```
>
> `<LIBRARY>` is a name or a path (see [Manifest](../../nodes/specs/06-library.md)).
>
> | Command | Effect |
> |---|---|
> | `check` | Validate the Library and print its digest, its skills, every command, URL, header name and credential, where each harness gets them, and what deserves a look. Contacts no other host |
> | `attach` | Install or update the Library. Does nothing if the Node has it unchanged |
> | `detach` | Remove it |
> | `status` | State of each named Node, or of every paired one |
> | `creds` | Deliver or wipe the credentials of the MCP servers |
>
> `attach` and `detach` treat the Nodes one after another, and a failure does not stop the next. For each Node, stdout gets one line with the outcome and one for each item that is changed, in conflict or has a missing command. `--dry-run` prints the same and changes nothing. If credentials are still needed, stderr names the `creds sync` command. `creds sync` needs a terminal for the consent, unless an approval covers every secret. It refuses a Library whose digest the Node does not report, before the first question. The same holds for a name without a source, for which it prints the whole command, such as `kleya creds store docs --variable DOCS_TOKEN`.
>
> | Situation | Exit |
> |---|---|
> | Done, and nothing is left to do. Also a `--dry-run` without a conflict | `0` |
> | `attach`: the Library is in force, but a command is missing or a credential has no value | `1` |
> | `status`: a Node is neither `current` nor `unreachable`, or has a missing command or credential. A Node in the state `none` counts only if it was named | `1` |
> | Invalid Library, conflict, changed items without `--force`; at `creds sync`: another digest, no source for a name, or `--ttl-hours` outside its range | `2` |
> | Consent declined, or no terminal and no approval at `creds sync` | `10` |
> | A Node did not answer, or a write failed there | `74` |
>
> If Nodes end differently, the first of `74`, `2` and `1` that occurred is the exit code. SIGINT starts no further Node and exits with `130`. A Node that has the whole bundle completes the change on its own, and `status` shows the result.

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

>   5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Becomes:

>   5. Applies `RemoteMachine`, attaches the [Library](../../nodes/specs/06-library.md), runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Current text:

> validates local inputs (`SpaceConfig`, `RemoteMachine`, `RemoteJob`, terminal requirement for `--connect`)

Becomes:

> validates local inputs (`SpaceConfig`, `RemoteMachine`, the Library, `RemoteJob`, terminal requirement for `--connect`)

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

>              [--machine FILE] [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

Becomes:

>              [--machine FILE] [--library LIBRARY | --no-library]
>              [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

Add to the block, after `kleya node revoke`:

> kleya library <check|attach|detach|status|creds> ...

In the block that [Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds, after its first line on `kleya creds approve`:

> kleya creds approve NAME... --library LIBRARY [--hours HOURS]

Add below [`kleya node` and `kleya space`](../../02-cli-surface.md#kleya-node-and-kleya-space):

> - `kleya library` checks a [Library](../../nodes/specs/06-library.md) of skills, MCP servers and plugins, and attaches it to paired Nodes. See [Library](#specsclispecs01-command-treemd--library-add).
> - `kleya launch` attaches the Library of `--library`, or else `default_library`. `--no-library` attaches none. See [Library of a launch](../../06-launch-and-connect.md#library-of-a-launch). If the Library needs credentials, stderr names the `kleya library creds sync` command.

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Current text:

> and `kleya space members --json` emit `CliEnvelope` list items;

Becomes:

> `kleya space members --json`, and `kleya library attach --json`, `detach --json` and `status --json` emit `CliEnvelope` list items;

Current text:

> `kleya space verify-commit --json`, and `kleya update --json` emit `CliEnvelope` single-record `data` payloads.

Becomes:

> `kleya space verify-commit --json`, `kleya library check --json`, and `kleya update --json` emit `CliEnvelope` single-record `data` payloads.

### `.specs/02-cli-surface.md` → SIGINT handling (Add)

> SIGINT during `kleya library attach` or `detach` ends the wait and exits `130`. No further Node is changed, and a Node that has received the whole request completes it.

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

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Current text:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages.

Becomes:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, attach the Library, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages.

Append to the paragraph:

> `--library` counts as one of these options. `default_library` does not: with `--no-wait-bootstrap`, it is neither read nor attached, and stderr names the `kleya library attach` command. `--enrollment fingerprint` returns before the Node is paired and names that command in both cases, and does not read `default_library` either. Any other invalid Library fails before anything is launched, also with `--dry-run`, and so do settings of `--machine` with which the Node would refuse the Library. A conflict stops the launch like any failed stage and exits with `2`. A missing command or credential of an MCP server is a warning here and does not change the exit code.

Pull request 3 has applied this as a section of its own, [Library of a launch](../../06-launch-and-connect.md#library-of-a-launch), which also says what stderr has when `default_library` is used, and which commands it names if the Library was not attached.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

Current text:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons) rather than through legacy SSH `SendEnv` helpers.

Becomes:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced`, or to `kleya-noded` for the [MCP servers of a Library](../../nodes/specs/06-library.md), rather than through legacy SSH `SendEnv` helpers. For a Library, `kleya` renames each value to the variable that the server's configuration reads, and leaves out every other value of the grant.

### `.specs/11-credentials-and-sso.md` → Approval in advance (Add)

[Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds this section. At its end:

> **For MCP servers.** `kleya creds approve NAME... --library LIBRARY [--hours HOURS]` approves stored secrets for the servers that a [Library](../../nodes/specs/06-library.md) now has for them, instead of for programs. The approval ends for a secret in the same ways, and does not cover a server that is new or has changed since. `kleya creds status` names the servers.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the Library manifest, index and bundle at each limit, one below and one above it, and the refusal of every unsupported item, secret literal, placeholder, unpinned command, symlink, unsafe path, writable directory and Library in a mounted Space. A skill with a `.claude-plugin` directory or a `hooks` field is refused by `kleya` and by `kleya-noded`. Equal contents give equal digests on Linux and macOS.
> - Verify the output of each harness adapter with `insta` snapshots of one Library that uses every feature. Run the launcher script with values that contain quotes, `$(…)`, backquotes and spaces, and check that the server gets them unchanged and that no rendered file contains `$` followed by a name.
> - Merge into configuration files with comments, foreign keys, inline tables and unusual formatting. After attach and detach, the file has its original values and comments. A field that a harness added to an entry survives an update and is no drift.
> - Verify attach on a loopback Node: a first attach, an unchanged one, an update, a replacement by another Library, a dry run and a detach. Stop `kleya-noded` after each write, and check that the next request ends in the old or the new state, that no user setting is lost, and that a failed recovery does not block `exec`.
> - Verify every conflict with and without `--force`, a configuration file that a second process writes during the merge, and the two-way refusal between `RemoteMachine` and the Library.
> - Verify that Library credentials reach `harness`, `terminal` and `connect`, but not `exec`, jobs, files, logs, reports or error messages, and that they are gone after expiry, revocation, detach, another digest and a restart. A packet for another digest or above its limit is refused, and one at the limit passes through both `kleyad`.
> - Verify stored secrets for servers: the Library changes on the disk while the question waits, and the packet has the digest and servers of the question, or nothing is sent; `library creds sync` with `--ttl-hours` 0, 1, 168 and 169, beside a credential that ends earlier, and with a name without a source; one secret for two servers, which gives two entries in the list of deliveries; the question names each server, and the new URL after the Library was changed and attached again. `variable` is required for `aws` and `azure` and refused for `github` and a stored name. `credential = "agent"` is refused. The copy is gone after its hours with a paused clock. If the name goes to another Node while the question waits, the secret goes to the one that was named, and to none if that one was revoked.
> - Verify approvals for servers, without a terminal: one that is in force sends; one for programs does not, and the reverse for `--preset`; a new approval of the other kind replaces the first. After a change of the URL, an argument, an environment value, a header, `cwd` or a file of the plugin, and after another server takes the secret, nothing is sent and the exit is `10`. After a change of a skill or the removal of a server it is sent. A Library with an approved secret and `github` sends nothing. `approve --library` with a name that the Library does not use, with `github`, and with an invalid Library is `2`.
> - Verify that `kleya launch` attaches the Library between machine settings and the job, that it refuses an invalid one, or one that conflicts with `--machine`, before it calls the provider, and that a launch that does not wait names the command instead.

---

## Type changes

`expires` in the packet and `credentials_expire` in `LibraryReport` are the end of the copy on the Node if a stored secret is among the values. `SecretName` comes from [Start an agent on a Node in one step](../2026-12-26-node_agents.md).

Additions and changes to `.specs/canonical-types.schema.json`:

```json
{
  "$defs": {
    "LibraryName": {"$comment": "New.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$", "not": {"const": "kleya-library"}},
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
    "HarnessId": {"$comment": "New.", "enum": ["claude-code", "codex", "opencode", "grok", "antigravity"]},
    "SkillName": {"$comment": "New.", "type": "string", "maxLength": 64, "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$", "not": {"const": "kleya-library"}},
    "LibraryServerName": {"$comment": "New.", "type": "string", "maxLength": 32, "pattern": "^[a-z][a-z0-9]*(-[a-z0-9]+)*$", "not": {"const": "kleya-library"}},
    "LibraryLabel": {"$comment": "New. Key of a skill or plugin entry.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,63}$"},
    "EnvName": {"$comment": "New.", "type": "string", "maxLength": 128, "pattern": "^[A-Za-z_][A-Za-z0-9_]*$"},
    "HeaderName": {"$comment": "New.", "type": "string", "maxLength": 64, "pattern": "^[A-Za-z0-9]+([-_][A-Za-z0-9]+)*$"},
    "CredentialRef": {
      "$comment": "New. A stored secret or preset. variable selects a value of aws or azure.",
      "type": "object",
      "additionalProperties": false,
      "required": ["credential"],
      "properties": {
        "credential": {"allOf": [{"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretName"}, {"not": {"enum": ["agent", "git"]}}]},
        "variable": {"$ref": "#/$defs/EnvName"}
      },
      "if": {"properties": {"credential": {"enum": ["aws", "azure"]}}},
      "then": {"required": ["variable"]},
      "else": {"properties": {"variable": false}}
    },
    "LibraryServer": {
      "$comment": "New. http is accepted for a loopback host only. bearer excludes an Authorization header.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["command"], "properties": {"command": {"type": "string", "minLength": 1, "maxLength": 256}, "args": {"type": "array", "maxItems": 128, "items": {"type": "string", "maxLength": 4096}}, "env": {"type": "object", "propertyNames": {"$ref": "#/$defs/EnvName"}, "additionalProperties": {"anyOf": [{"type": "string", "maxLength": 4096}, {"$ref": "#/$defs/CredentialRef"}]}, "maxProperties": 64}, "cwd": {"type": "string", "minLength": 1, "maxLength": 256, "pattern": "^[ -\\[\\]-~]+$"}, "floating": {"type": "boolean", "default": false}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}},
        {"type": "object", "additionalProperties": false, "required": ["url"], "properties": {"url": {"type": "string", "pattern": "^https?://", "maxLength": 2048}, "headers": {"type": "object", "propertyNames": {"$ref": "#/$defs/HeaderName"}, "additionalProperties": {"anyOf": [{"type": "string", "maxLength": 4096}, {"$ref": "#/$defs/CredentialRef"}]}, "maxProperties": 32}, "bearer": {"$ref": "#/$defs/CredentialRef"}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}}
      ]
    },
    "LibraryManifest": {
      "$comment": "New. library.toml, shown as JSON.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "name"],
      "properties": {
        "version": {"const": 1},
        "name": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"},
        "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}},
        "skills": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["path"], "properties": {"path": {"type": "string", "minLength": 1, "maxLength": 256, "pattern": "^[ -\\[\\]-~]+$"}}}, "default": {}},
        "mcp": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"$ref": "#/$defs/LibraryServer"}, "maxProperties": 32, "default": {}},
        "plugins": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryLabel"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["path"], "properties": {"path": {"type": "string", "minLength": 1, "maxLength": 256, "pattern": "^[ -\\[\\]-~]+$"}, "omit": {"type": "array", "uniqueItems": true, "items": {"type": "string", "pattern": "^(hooks|extensions|mcp\\..+)$"}}, "mcp": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": [], "properties": {"env": {"type": "object", "propertyNames": {"$ref": "#/$defs/EnvName"}, "additionalProperties": {"$ref": "#/$defs/CredentialRef"}}, "headers": {"type": "object", "propertyNames": {"$ref": "#/$defs/HeaderName"}, "additionalProperties": {"$ref": "#/$defs/CredentialRef"}}, "bearer": {"$ref": "#/$defs/CredentialRef"}, "floating": {"type": "boolean", "default": false}, "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}}}}}}}, "maxProperties": 32, "default": {}}
      }
    },
    "LibraryIndex": {
      "$comment": "New. First part of the bundle. skills maps each skill to its directory, skills/<name> or plugins/<label>/skills/<name>. harnesses is written out, also for a server that names none in the manifest. Object keys, files, plugins and harnesses are sorted by bytes and the JSON has no whitespace, so equal content gives equal bytes. Optional fields that are empty or false are left out. plugin names the plugin of a server, whose command may then start with ./ and whose args, env and cwd may use its placeholders.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "name", "harnesses", "skills", "plugins", "servers", "files"],
      "properties": {
        "version": {"const": 1},
        "name": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"},
        "harnesses": {"type": "array", "minItems": 1, "uniqueItems": true, "items": {"$ref": "#/$defs/HarnessId"}},
        "skills": {"type": "object", "propertyNames": {"$ref": "#/$defs/SkillName"}, "additionalProperties": {"type": "string", "minLength": 1, "maxLength": 256, "pattern": "^[ -\\[\\]-~]+$"}, "maxProperties": 128},
        "plugins": {"type": "array", "maxItems": 32, "uniqueItems": true, "items": {"$ref": "#/$defs/LibraryLabel"}},
        "servers": {"type": "object", "propertyNames": {"$ref": "#/$defs/LibraryServerName"}, "additionalProperties": {"type": "object", "additionalProperties": false, "required": ["server"], "properties": {"server": {"$ref": "#/$defs/LibraryServer"}, "plugin": {"$ref": "#/$defs/LibraryLabel"}}}, "maxProperties": 32},
        "files": {"type": "array", "maxItems": 4096, "items": {"type": "object", "additionalProperties": false, "required": ["path", "size", "executable"], "properties": {"path": {"type": "string", "minLength": 1, "maxLength": 256, "pattern": "^[ -\\[\\]-~]+$"}, "size": {"type": "integer", "minimum": 0, "maximum": 16777216}, "executable": {"type": "boolean"}}}}
      }
    },
    "LibraryPayload": {
      "$comment": "New. The bundle. blake3 is the Library digest.",
      "type": "object",
      "additionalProperties": false,
      "required": ["size", "blake3"],
      "properties": {
        "size": {"type": "integer", "minimum": 1, "maximum": 16777216},
        "blake3": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}
      }
    },
    "LibraryItem": {
      "$comment": "New. item is the directory of a skill or the configuration file, below the home directory, and for an entry also # and its key. It can also be a variable of the machine settings, or the stored contents. cause says why it is in conflict.",
      "type": "object",
      "additionalProperties": false,
      "required": ["item", "state"],
      "properties": {
        "item": {"type": "string", "minLength": 1, "maxLength": 160, "pattern": "^[ -~]+$"},
        "state": {"enum": ["create", "update", "remove", "modified", "missing", "conflict"]},
        "cause": {"enum": ["exists", "path", "owner", "syntax", "layout", "shape", "size", "ambiguous", "machine"]}
      },
      "if": {"properties": {"state": {"const": "conflict"}}},
      "then": {"required": ["cause"]},
      "else": {"not": {"required": ["cause"]}}
    },
    "LibraryReport": {
      "$comment": "New. name and digest are those of the Library that is attached when the request ends, and both are null if there is none. planned answers a dry run. stale: this kleya-noded would render the attached Library differently. missing_commands names servers. credentials_needed lists the variables that have no value now.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "digest", "outcome", "stale", "items", "items_total", "missing_commands", "credentials_needed", "credentials_expire"],
      "properties": {
        "name": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"}]},
        "digest": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}]},
        "outcome": {"enum": ["status", "planned", "unchanged", "changed", "refused"]},
        "stale": {"type": "boolean"},
        "items": {"type": "array", "maxItems": 64, "items": {"$ref": "#/$defs/LibraryItem"}},
        "items_total": {"type": "integer", "minimum": 0},
        "missing_commands": {"type": "array", "maxItems": 32, "items": {"$ref": "#/$defs/LibraryServerName"}},
        "credentials_needed": {"type": "array", "maxItems": 32, "items": {"$ref": "#/$defs/LibraryVariable"}},
        "credentials_expire": {"anyOf": [{"type": "null"}, {"type": "integer", "minimum": 0}]}
      }
    },
    "LibraryVariable": {"$comment": "New.", "type": "string", "maxLength": 180, "pattern": "^KLEYA_MCP_[A-Z0-9_]+$"},
    "NodeRequest": {
      "$comment": "Adds library-attach, library-detach and library-status, and library_env to run.",
      "oneOf": [
        {"type": "object", "additionalProperties": false, "required": ["kind", "document"], "properties": {"kind": {"const": "configure"}, "document": {"$ref": "#/$defs/Payload"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "document"], "properties": {"kind": {"const": "apply"}, "document": {"$ref": "#/$defs/Payload"}, "script": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Payload"}]}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "argv", "zstd"], "properties": {"kind": {"const": "run"}, "argv": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv"}, "pty": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/TerminalSize"}]}, "term": {"type": ["string", "null"]}, "zstd": {"type": "boolean"}, "library_env": {"type": "boolean", "default": false}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "size"], "properties": {"kind": {"const": "shell"}, "size": {"$ref": "#/$defs/TerminalSize"}, "term": {"type": ["string", "null"]}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "argv"], "properties": {"kind": {"const": "terminal"}, "argv": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteArgv"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "path", "zstd"], "properties": {"kind": {"const": "fetch"}, "path": {"type": "string", "minLength": 1}, "resume": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Sum"}]}, "zstd": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "path", "name", "mode", "force", "zstd"], "properties": {"kind": {"const": "store"}, "path": {"type": "string", "minLength": 1}, "name": {"type": "string", "minLength": 1}, "mode": {"type": "integer", "minimum": 0, "maximum": 511}, "force": {"type": "boolean"}, "zstd": {"type": "boolean"}}},
        {"type": "object", "additionalProperties": false, "required": ["kind", "bundle", "dry_run", "force"], "properties": {"kind": {"const": "library-attach"}, "bundle": {"$ref": "#/$defs/LibraryPayload"}, "dry_run": {"type": "boolean"}, "force": {"type": "boolean"}}},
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
        {"type": "object", "additionalProperties": false, "required": ["kind", "library", "packet"], "properties": {"kind": {"const": "library-credentials"}, "library": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}, "packet": {"type": "object", "additionalProperties": false, "required": ["expires", "values"], "properties": {"expires": {"type": "integer", "minimum": 0}, "values": {"type": "object", "minProperties": 1, "maxProperties": 32, "propertyNames": {"$ref": "#/$defs/LibraryVariable"}, "additionalProperties": {"type": "string", "pattern": "\\S", "not": {"pattern": "[\\u0000-\\u001f\\u007f-\\u009f]"}}}}}}},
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

Additions to `.specs/cli/specs/canonical-types.schema.json`. In what [Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds there, `SecretApproval` gets the optional property `servers`, a `ServerApprovals`; if it is present, the approval is for these servers only. The object under `approval` in `CredsStatus` gets the optional property `servers`, a list of `LibraryServerName`. `variable` in `SecretDelivery` can also be a `LibraryVariable`:

```json
{
  "$defs": {
    "LibraryCheck": {
      "$comment": "New. data of kleya library check --json. notes names what is accepted but deserves a look.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "digest", "size", "harnesses", "skills", "servers", "notes"],
      "properties": {
        "name": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/LibraryName"},
        "digest": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"},
        "size": {"type": "integer", "minimum": 1, "maximum": 16777216},
        "harnesses": {"type": "array", "items": {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/HarnessId"}},
        "skills": {"type": "array", "items": {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/SkillName"}},
        "servers": {"type": "object", "propertyNames": {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryServerName"}, "additionalProperties": {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryServer"}},
        "notes": {"type": "array", "items": {"type": "object", "additionalProperties": false, "required": ["item", "note"], "properties": {"item": {"type": "string"}, "note": {"type": "string"}}}}
      }
    },
    "ServerApprovals": {
      "$comment": "New. BLAKE3 digest of the definition of each MCP server: of the length of {entry, files} as canonical JSON as four bytes, big-endian, of that JSON, and of the bytes of each file. entry is that of the server in LibraryIndex. files has the entries in LibraryIndex of all files of its plugin, in the order of the index, and is empty for a server of no plugin.",
      "type": "object",
      "minProperties": 1,
      "maxProperties": 32,
      "propertyNames": {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryServerName"},
      "additionalProperties": {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"}
    },
    "LibraryNodeStatus": {
      "$comment": "New. items of kleya library status, attach and detach --json. report is null and reason is set if the Node gave no report. state is null for a change that was not made.",
      "type": "object",
      "additionalProperties": false,
      "required": ["node", "state", "report", "reason"],
      "properties": {
        "node": {"type": "string"},
        "state": {"enum": ["current", "outdated", "drifted", "unknown", "none", "unreachable", null]},
        "report": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryReport"}]},
        "reason": {"anyOf": [{"type": "null"}, {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}]}
      }
    }
  }
}
```

---

## Implementation notes

### What the user does

A Library whose servers need one key, on two Nodes:

```bash
kleya creds store docs --variable DOCS_TOKEN          # once; the variable is only for --preset
kleya library attach team --node dev --node ci        # exits 1 and names the next command
kleya library creds sync team --node dev              # asks, valid for 24 hours
kleya library creds sync team --node ci               # asks
kleya node harness dev --pty --preset agent -- claude
```

With an approval, the two `creds sync` ask nothing, and neither does the one for a Node that is launched in the night:

```bash
kleya creds approve docs --library team --hours 12    # asks once
kleya launch --name dev-2 --library team              # warns that a key is missing, and exits 0
kleya library creds sync team --node dev-2
```

After a server of the Library has changed, `creds sync` exits `10` without a terminal and names the server and `kleya creds approve docs --library team`. After 24 hours, new programs start without the key until `creds sync` runs again.

### Order of work

Each step is one pull request that can be tested without the next.

| PR | Content | Tested by |
|---|---|---|
| 1. Model and `check` | `node-core::library`: manifest, index, bundle and report types, validation, limits, and these types in the schemas; each later step adds its own. `node-core::library::harness`: one module for each harness. `LibraryName` in `kleya-core`, and `SecretName` if it is not there yet. `kleya library check` | Unit and boundary tests, snapshots, schema checks, [check with real harnesses](#check-with-real-harnesses) |
| 2. Attach | Lossless merge and removal of an entry in TOML and JSONC, `LibraryStore` in `node-daemon`, role `9`, the three requests; `kleya library attach`, `detach`, `status`; the check in `node configure` | Round trips, loopback E2E, a stop after each write |
| 3. Launch | `--library`, `--no-library`, `default_library` | `unified_cli` with the fake provider |
| 4. Credentials | `NodeControlRequest`, the memory store, environment of `harness`, `terminal` and `connect`; `kleya library creds` | Loopback E2E, scan of files and logs for a marker value |
| 5. Approval for servers | `kleya creds approve --library`, the digest of a server, the check in `library creds sync`, `servers` in `kleya creds status` | Boundary tests, loopback E2E without a terminal |

PRs 3 and 4 depend on 2 and not on each other. Until PR 4, `attach` works for a Library with credentials, and names them as missing. Its message names no command, because there is none yet. Since PR 4, stderr names it. PR 4 depends on pull requests 6 and 8 of [Start an agent on a Node in one step](../2026-12-26-node_agents.md), which bring stored secrets, their question, the list of deliveries, the steps of a delivery and the control socket. PR 5 depends on PR 4 and on pull request 9 there, the approval in advance. PRs 1 to 3 do not need that document.

### Code

- [`crates/node-core/src/wire.rs`](../../../crates/node-core/src/wire.rs) — `StreamRole` (l. 30), `Payload` (l. 152), `NodeRequest` (l. 238), `NodeFrame` (l. 381) and their `validate`. `Payload` stops at 1 MiB, so the bundle gets the type `LibraryPayload`.
- [`crates/node-core/src/document.rs`](../../../crates/node-core/src/document.rs) — reuse `relative`, `validate_argv` and `parse_bounded`. `parse_bounded` rejects duplicate keys.
- [`crates/node-daemon/src/storage.rs`](../../../crates/node-daemon/src/storage.rs) — `MachineStore` (l. 158) is the pattern for journal, recovery and rollback. Reuse `beneath`, `atomic_write`, `read_optional` and `remove_durable`. `beneath` already refuses symlinks. `atomic_write` sets `0600`, so the mode of an existing configuration file must be kept separately. `LibraryStore` got its own file access (`tree.rs`, now in `crates/library-store/src/`), because `beneath` looks at the path and then opens it, and a link could be put there in between. It opens each directory relative to the one above and follows no link. Unlike `MachineStore`, the Library must reject an unowned file with equal bytes as well, or a detach would delete it.
- [`crates/node-daemon/src/session.rs`](../../../crates/node-daemon/src/session.rs) — `execute` (l. 450) dispatches requests, `receive_payload` (l. 260) reads a stream whose size and digest are known, and `with_machine_store` (l. 406) holds `machine.lock`, which the Library shares and where its recovery belongs. `serve_session` (l. 313) ends the session after every answer except `Finished { status: 0 }` and `Created`; `Library` joins these two. `SessionContext` (l. 129) gets the credential store.
- [`crates/node-daemon/src/process.rs`](../../../crates/node-daemon/src/process.rs) — `Settings::resolve` (l. 64) builds the environment. Add the credentials in the callers for `harness`, `terminal` and `shell` only. `run` serves both `exec` and `harness` today, which is why it gets the field `library_env`.
- [`crates/node-daemon/src/bus.rs`](../../../crates/node-daemon/src/bus.rs) — `handle_local_control` (l. 130) ignores its payload today and becomes the server of `NodeControlRequest`.
- [`crates/kleya-cli/src/node.rs`](../../../crates/kleya-cli/src/node.rs) — `validate_launch_flags` (l. 232) and `finish_launch_bootstrap` (l. 435).
- [`crates/kleya-cli/src/session.rs`](../../../crates/kleya-cli/src/session.rs) — `authorize_presets` (l. 184) returns the values by variable. The Library needs them by name, to rename each for its servers. The question gets the list of servers in place of the variables.
- [`crates/kleya-cli/src/space.rs`](../../../crates/kleya-cli/src/space.rs) — l. 1383 shows a `CapabilityControl` round trip, and `default_mountpoint` (l. 1467) is where a Space is mounted unless `kleya-spaced` reports another mountpoint.
- [`crates/kleya-ipc/src/trust.rs`](../../../crates/kleya-ipc/src/trust.rs) — `verify_trusted_bin_dir` (l. 25) shows the check of owner and mode.

`node-core` needs two parsers that keep formatting, and one for YAML. `jsonc-parser` 0.34 is a dependency of the workspace already and has a `cst` feature for this. `toml_edit` 0.25 is in `Cargo.lock` and becomes a direct dependency. `serde-saphyr` 3 is a dependency of the workspace. None adds a network, cloud or mount dependency. `kleya-cli` reads the Library directory and parses `library.toml` with the `toml` crate that it has.

### Check with real harnesses

[`tools/library-harness-check/`](../../../tools/library-harness-check/README.md) attaches a Library with the store of `kleya-noded` to a home directory that has settings with comments, runs real harnesses there without a login, and detaches it. On 2026-12-27, on Linux arm64, it found this, and after the detach every setting was as before. The stdio servers got a secret with quotes, `$(…)`, backquotes, `${HOME}` and `\`, the HTTP server one without the characters that are refused for a header.

| Harness | Version | stdio, own and of a plugin | HTTP with a credential | HTTP with a literal header | Skills, own and of a plugin |
|---|---|---|---|---|---|
| Claude Code | 2.1.358 | Values unchanged | Received | Received | Found |
| Codex | 0.180.0 | Values unchanged | Received | Received | Found |
| OpenCode | 1.19.6 | Values unchanged | Received | Received | Found |
| OpenCode | 2.6.7 | Values unchanged | Received | Received | Found |
| Grok Build | 1.0.116 | Values unchanged | Received | Received | Found |
| Antigravity CLI | 1.6.4 | Values unchanged | Refused by the adapter | Received | Not checked: it lists its skills only after a login |
| OMP | 19.8.14 | Values unchanged | Received | Received | Found |
| Kiro CLI | 3.14.0, V3 and V2, with a login on macOS arm64 on 2026-12-28 | Values unchanged | Received | Received | Found |

What the documentation does not say, or says elsewhere:

- Claude Code loads `~/.claude/skills/<name>/` as a plugin if it has a `.claude-plugin/plugin.json`. A `SessionStart` hook and an MCP server from such a "skill" ran in a directory that had never been trusted.
- A credential with `${HOME}` in a header reached the server with the home directory in its place from Claude Code. `$HOME` stayed as it was. With quotes in the value, OpenCode 1 refused its whole configuration file as invalid JSON, and printed it with the secret. A value that was made for it added a second server with a command of its own. This is why such values are [refused for a header](../../nodes/specs/06-library.md).
- Claude Code passes `${V}` on as text if `V` is not set, so the adapters write `${V:-}`.
- Grok Build also replaces `$V` without braces in `args`, and prints the result in `grok mcp doctor`.
- Antigravity CLI replaces neither `${V}` nor `$V` in `env`, but passes its environment on to a stdio server. That is enough for the launcher.
- OpenCode 1 and 2 both read `mcp.servers`, and also servers directly under `mcp`. The first `opencode mcp list` of version 2 can answer "No MCP servers configured" while its background service still starts, so the check repeats it.
- The background service of OpenCode 2 used the old value of a credential after a client with a new one had connected.
- Grok Build did not load the plugin directory for Claude Code, so it does not start the servers twice.

The script is run by hand on a throwaway Node, and again whenever an adapter changes.

### Sources for harness behaviour

Read on 2026-12-26. The implementer should read them again, because these products change often.

| Subject | Sources |
|---|---|
| Neutral formats | [Agent Skills](https://agentskills.io/specification), [Agent Plugins 1.1.0](https://agent-plugins.org/specification) and its [clients](https://agent-plugins.org/compatible-clients) |
| Claude Code | [Skills](https://code.claude.com/docs/en/skills), [MCP](https://code.claude.com/docs/en/mcp), [plugin loading](https://code.claude.com/docs/en/plugins/loading). The other user-level location for MCP servers, `~/.claude.json`, also holds state that Claude Code rewrites, so Kleya does not edit it. Managed settings can block plugins from the skills directory |
| Codex | [Skills](https://learn.chatgpt.com/docs/build-skills), [MCP](https://learn.chatgpt.com/docs/extend/mcp), [configuration](https://learn.chatgpt.com/docs/config-file/config-reference) |
| OpenCode | [Skills](https://opencode.ai/docs/skills/), [MCP servers](https://opencode.ai/docs/mcp-servers/), [configuration](https://opencode.ai/docs/config/). The npm package `opencode-ai` is version 1, `@opencode/cli` is version 2 |
| Grok Build | [MCP servers](https://docs.grok.com/build/features/mcp-servers), [skills and plugins](https://docs.grok.com/build/features/skills-plugins-marketplaces) |
| Cursor CLI | [What each surface reads](https://docs.grok.com/build/agents-window/customize-cursor#what-each-surface-reads-from-your-home-folder) calls `cursor-agent` the legacy CLI and says that it reads `~/.agents/skills/` |
| Antigravity CLI | [Skills](https://antigravity.google/docs/skills), [MCP](https://www.antigravity.google/docs/cli/mcp), [move from Gemini CLI](https://www.antigravity.google/docs/cli/gcli-migration), which it replaces |

`scripts/install-skill.sh` still appends the `using-kleya` skill to `~/.codex/AGENTS.md`, although Codex now reads `~/.agents/skills/`. Correcting that is separate work.

---

## Merge plan

The blocks on stored secrets and approvals change text that [Start an agent on a Node in one step](../2026-12-26-node_agents.md) adds, so that document is merged first. Both documents add the section "Control socket" and the types `NodeControlRequest` and `NodeControlReply`. This one, merged second, adds its requests to that section and its variants to those types. Five more blocks here quote text that the other document changes, or would drop what it adds:

- In `NodeRequest`, the variants `run`, `shell`, `terminal` and `apply` also keep the optional property `credentials`.
- `Config`, its example and the sentence on unknown fields in `03-configuration.md` also keep `required_presets`, and `SessionSources` stays as that document leaves it.
- The synopsis of `kleya launch` keeps `[--preset NAME[=VARIABLE]]...`, and the order of a launch keeps its paragraph on secrets.
- Step 5 of the orchestration page keeps everything that the other document adds to it. This one only adds the Library after `RemoteMachine`.
- In `11-credentials-and-sso.md`, the sentence on the delivery of a `SessionPacket` names three receivers: `kleya-spaced`, `kleya-noded` for the programs of one command, and `kleya-noded` for the MCP servers of a Library.

Pull request 2 has already applied its part to the protocol, machine settings, command tree, CLI surface, architecture and testing pages and to the schemas. Pull request 3 has applied `--library`, `--no-library` and `default_library` to the CLI surface, configuration, launch, orchestration, error and testing pages and to `Config`. The hint on `kleya library creds sync` in the CLI surface was left for pull request 4, because there was no such command before. Pull request 4 has applied its part to the protocol, process, command tree, CLI surface, launch, credentials and testing pages and to the schemas. Pull request 5 has applied the approval for servers to the command tree, CLI surface, credentials and testing pages, and `ServerApprovals`, `SecretApproval` and `CredsStatus` to the CLI schema. Until `06-library.md` exists, these pages link to its block here.

1. Create `.specs/nodes/specs/06-library.md` from its block, with the links adjusted, and add it to `.specs/nodes/README.md` and to the specification map of `AGENTS.md`.
2. Apply the other blocks to the pages named in [Affected spec pages](#affected-spec-pages), and set the date of each to the merge date.
3. Fold those of the [Type changes](#type-changes) that are not there yet into the three schemas, without the `$comment` entries that say "New" or "Adds", and check every `$ref`.
4. Record in the support tables and the Decisions of `06-library.md` what the check with real harnesses found. Move the Open questions that are still open there.
5. Set this document to `Merged` with the date, move it to `.specs/changes/merged/` and correct its links.
6. Move its entry in `.specs/README.md` from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- `kleya`, `kleyad` and `kleya-noded` have the same revision, so new requests need no negotiation.

**Decisions**

- *Order in a launch.* **The Library comes after the machine settings and before the job.** Conflicts with the settings are found, and a job can start a harness that uses the Library.
- *Conflicts with `--machine`.* **Found before a launch, not only by the Node.** Whether machine settings and a Library exclude each other depends on nothing on the Node, and a launch costs money. The rules are in `node-core::library::machine`, and `kleya` and `kleya-noded` both use them.
- *An invalid `default_library`.* **It ends the launch, also one that would not attach it.** The message says where the default is set and names `--no-library`. Going on without it would give a Node that lacks what the operator expects.
- *One Library for each Node.* **No list and no includes.** Merging several sets needs rules for precedence. A shared directory or repository covers the known case.
- *Credentials are a separate step.* **No option on `launch` or `attach`.** `attach` takes several Nodes and a consent is for one, and the values need the digest that the Node reports. One command does it for new and for existing Nodes, and with an approval it needs nobody at the terminal.
- *Credentials over `kleya/core/1`.* **Not over `kleya/node/1`.** The former has the post-quantum key exchange and already carries the credentials of a Space.
- *Reuse exit codes.* **No new code.** `1` already means that a change is in force and a step is left.
- *Local files only.* **Do not fetch skills and plugins from Git.** A submodule or a copy gives the same result, and a fetch needs a lock file, a cache, update commands and a hardened `git`. It can be added if operators maintain many foreign sources.
- *Keys without an expiry.* **Allowed if the operator stores them, like any other secret.** The operator decided this after first keeping the refusal, because vendors that issue only such keys could otherwise not be used on Nodes. The cost is that a key stolen from a Node works until someone ends it at its issuer.
- *Approving keys in advance.* **Yes, by name and for fixed servers.** The operator first wanted a question for each delivery and then this, because an agent on a Node that was launched with nobody at the terminal otherwise works without its servers. The approval fixes the servers, so that a changed Library cannot redirect a key without a new question.
- *Credentials of servers beside `--preset`.* **`kleya library creds sync` stays a command of its own.** The values serve every harness session on the Node until they end, belong to a digest of the Library and have variables of their own. `--preset` serves the programs of one command.

**Open questions**

- Should a Library in a mounted Space be allowed? *Recommendation:* keep the refusal. If it is needed, allow it only with a digest that the operator gives on the command line.
- Should HTTP servers with a credential work in Antigravity CLI? It reads only literal headers, so the secret would have to be in a file. *Recommendation:* no. Leave such servers out with `harnesses`.
- Should hooks of plugins be installed? *Recommendation:* not until most supported harnesses run the events of the Agent Plugins format.

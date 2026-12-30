# 06 — Library of Skills, MCP Servers and Plugins

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** nodes

A **Library** is a named set of skills, MCP servers and plugins that an operator defines once and attaches to Nodes. A Library can also be used [on the operator's own machine and in one project](../../cli/specs/04-local-library.md), with the same manifest, adapters and rules. `kleya` validates and packs it, and `kleya-noded` installs it for every supported coding harness. The types are in [`canonical-types.schema.json`](canonical-types.schema.json).

---

## Manifest

A Library is a directory with a `library.toml` and its contents. A `<LIBRARY>` argument that contains `/` is the path of such a directory. Any other is a name and means `~/.config/kleya/libraries/<name>/`, whose manifest must carry the same `name`.

```toml
version = 1
name = "team"
# Optional. Default: every harness in "Supported harnesses".
harnesses = ["claude-code", "codex", "opencode", "grok"]

[skills.review]                         # one skill, or a directory of skills
path = "skills/review"

[mcp.docs]                              # Streamable HTTP
url = "https://mcp.example.com/docs"
headers = { X-Tenant = "public" }
bearer = { credential = "docs" }

[mcp.issues]                            # stdio
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
env = { LOG_LEVEL = "warn", ISSUES_TOKEN = { credential = "github" } }

[plugins.deploy]                        # an Agent Plugins package
path = "plugins/deploy"
omit = ["hooks"]

[plugins.deploy.mcp.deployment-api]     # settings for one server of the plugin
bearer = { credential = "deploy" }
```

| Item | Meaning |
|---|---|
| `[skills.<label>]` | `path` is a directory with a `SKILL.md`, or one whose immediate children all have one. A loose file beside these children is not sent, and `check` names it. The skill's `name` decides where it is installed; the label only names the entry |
| `[mcp.<name>]` | One MCP server: either `command` with `args`, `env` and `cwd`, or `url` with `headers` and `bearer`. A `command` is a name or an absolute path. `cwd` is a directory below the home directory of the Node. Without it, the harness decides |
| `[plugins.<label>]` | `path` is a directory with a `plugin.json` |
| `[plugins.<label>.mcp.<server>]` | Adds credentials, `harnesses` or `floating` to a server of the plugin. A name that the plugin does not have, or a variable or header that it already sets, is an error |
| `harnesses` on a server | Limits this server to some of the Library's harnesses. Any other harness is an error |

`library.toml` rejects unknown fields and duplicate keys. Two items that would install a skill or a server of the same name are an error. The name `kleya-library` is reserved.

**Literals.** A literal in `command`, `args`, `env`, `cwd`, `url` or `headers` that contains `{{`, `{env:`, `{file:`, or a `$` followed by `{`, `_` or a letter is refused, because some harnesses expand it and others do not. In the files of a plugin, `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are allowed. Literals contain no control characters. A `url` has no user name, password or fragment, and `http://` is accepted for a loopback host only.

## Contents

All contents are files below the Library directory. To use a skill or plugin from a Git repository, the operator puts it there, as a copy, a subtree or a submodule. Kleya fetches nothing.

- The Library directory and everything that is read from it belongs to the operator or `root` and is not writable by group or others.
- A Library inside the mountpoint of a mounted Space, or around one, is refused, after links in its path are resolved, because every host that can write to the Space could change what the operator's other Nodes run. Any NFS file system from a loopback address or, on macOS, from a Unix socket counts as a Space. The path as it was given is checked before its links are resolved too, so this also holds if the daemon of the Space does not answer.
- Symlinks and special files are refused. Paths are printable ASCII without `\`, and no two paths of one directory differ only by case. `.git` and `.DS_Store` are left out at every level, before any other rule applies.

**Skills** follow the Agent Skills specification: `name` is 1–64 characters of `a-z`, `0-9` and single inner hyphens, and `description` is 1–1,024 characters. The frontmatter is a YAML mapping without duplicate or merge (`<<`) keys. Harnesses have different parsers, so it is also refused if two of them could find a different end or different fields: it begins and ends with a line `---`, has line feeds only, no control character, and no other line that begins with `---` or `...`. A skill may contain more than instructions, so these are refused, although some harness accepts them:

| In a skill | Reason |
|---|---|
| Any file or directory whose name begins with `.` | With a `.claude-plugin/plugin.json`, Claude Code loads the skill as a plugin and runs its hooks and MCP servers at the start of a session, without a question |
| The frontmatter field `hooks` | Claude Code runs these commands |

`kleya library check` names every other frontmatter field that the specification does not have, every `allowed-tools`, every body that contains `` !` `` or a block that begins with `` ```! `` (commands that Claude Code runs when it loads the skill), every `agents/openai.yaml` at any depth (which can declare MCP servers to Codex), and every further `SKILL.md` deeper in a skill, which must pass the same rules because some harnesses search every depth. These are accepted, because they take effect only once the skill is used.

## Neutral plugin

A plugin is a package in the vendor-neutral Agent Plugins 1.x format: a `plugin.json` at its root, with `skills/<name>/SKILL.md` and `mcp.json` in their fixed places. Kleya does not install it through the plugin manager of any harness. It takes the parts that every supported harness can use, skills and MCP servers, and installs them like the Library's own.

| Part of the package | Treatment |
|---|---|
| `skills/` | Each skill is installed under its own name, which must be that of its directory, by the same rules as above |
| `mcp.json`, `stdio` and `streamable-http` | Each server is installed under its own name, which must be a `LibraryServerName` |
| `${PLUGIN_ROOT}`, `${PLUGIN_DATA}` | Replaced by absolute paths on the Node in `args`, `env` and `cwd`, and set in the environment of the plugin's stdio servers |
| `mcp.json`, `sse` | No common support. Refused unless `omit` lists `mcp.<server>` |
| `hooks.json` | No common support. Refused unless `omit` lists `hooks`; then it is not sent |
| A field `extensions` in `plugin.json` or of a server in `mcp.json`, or a root directory with a `.` in its name | Belongs to one client. Refused unless `omit` lists `extensions`; then the directory is not sent, and the field has no effect. The message names the first file of the directory that is the reason |
| A root directory with a `.` in its name that has only `marketplace.json` files, such as `.agents/plugins/marketplace.json` | A list of plugins for the marketplace of one harness, which nothing on a Node needs. Not sent, also without `omit`, and `kleya library check` says so. It counts as a list only if it is JSON with an array `plugins` whose entries have only fields that describe a plugin or say where it is, such as `name`, `source`, `policy` and `category`. Any other field, such as `hooks`, `themes` or one that Kleya does not know, could add a part to a plugin |
| Any other entry at the root | Sent with the package. `kleya library check` names it |

`mcp.<server>` in `omit` leaves out a server of any transport. An `omit` entry that matches nothing is an error. A package with only a client-specific manifest, such as `.claude-plugin/plugin.json`, is not a neutral plugin. Its `skills/` directory can be used as a `[skills.<label>]` path, and its MCP servers are declared in `library.toml`.

## Supported harnesses

An adapter for each harness is built into `node-core`. It is a pure function from the Library and the paths of the Node to files and configuration entries. All adapters named by the Library run on every attach, whether the harness is installed or not, so a harness that is installed later finds the Library in place.

| Harness | Skills | MCP servers |
|---|---|---|
| `claude-code` | `~/.claude/skills/<name>/` | Plugin directory `~/.claude/skills/kleya-library/` with `.claude-plugin/plugin.json` and `.mcp.json` |
| `codex` | `~/.agents/skills/<name>/` | `[mcp_servers.<name>]` in `~/.codex/config.toml` |
| `opencode` | `~/.agents/skills/<name>/` | `mcp.servers.<name>` in `~/.config/opencode/opencode.json` or `opencode.jsonc` |
| `grok` | `~/.agents/skills/<name>/` | `[mcp_servers.<name>]` in `~/.grok/config.toml` |
| `antigravity` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.gemini/config/mcp_config.json` |
| `kiro` | `~/.kiro/skills/<name>/` | `mcpServers.<name>` in `~/.kiro/settings/mcp.json` |
| `omp` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.omp/agent/mcp.json` |

`~/.agents/skills/` is written for every Library. Any other harness that reads this shared location gets the skills too, but no MCP servers, and `kleya library check` states this limit. On a Node, only the user-level configuration is written. A project's own configuration is never touched, and where a harness lets a project override the user level, it still does. The adapters also know the places in a project, which only [`kleya library use --project`](../../cli/specs/04-local-library.md#projects) uses.

| Harness | stdio server | Streamable HTTP server | Header with a credential |
|---|---|---|---|
| `claude-code` | `type = "stdio"`, `command`, `args`, `env` | `type = "http"`, `url`, `headers` | `${V:-}` |
| `codex` | `command`, `args`, `env`, `env_vars` | `url`, `http_headers`, `env_http_headers` | `V` in `env_http_headers` |
| `opencode` | `type = "local"`, `command` (with the arguments), `environment` | `type = "remote"`, `url`, `headers`, and `oauth = false` if there is a credential | `{env:V}` |
| `grok` | `command`, `args`, `env` | `url`, `headers` | `${V:-}` |
| `antigravity` | `command`, `args`, `env` | `serverUrl`, `headers` | Refused |
| `kiro` | `command`, `args`, `env` | `url`, `headers` | `${V}` |
| `omp` | `type = "stdio"`, `command`, `args` | `type = "http"`, `url`, `headers` | `V` |

`V` is a [variable of the Library](#credentials-for-mcp-servers). *Refused* means that validation fails, on the operator's machine and before any Node is contacted, until the server's `harnesses` leaves that harness out. Nothing is dropped without an entry in the manifest that says so.

Without the credential, Kiro sends the text `${V}` in the header, and OMP the text `V`. Neither text is a secret.

**Launcher.** A stdio server with a credential or a `cwd` is started through `/bin/sh -c <script> sh [<cwd>] <command> <args>…`, in the same form for every harness, except that OMP gets `/usr/bin/env` before it for a server with literals in `env`:

```sh
if printenv V >/dev/null; then export NAME="$(printenv V)"; fi; # once for each credential
cd "$1" && shift && exec "$@"                                   # without cwd: exec "$@"
```

The script never contains `$V`, because Grok Build replaces that by the value before the shell sees it. The secret would then appear in the process list and be run as shell text. The comments above are not part of the script. For `codex`, `env_vars` lists each `V`, since Codex passes no other variables on. A plugin's command that begins with `./` becomes an absolute path. Its `cwd` is the plugin's root unless its `mcp.json` names another directory below the root or below `${PLUGIN_DATA}`.

**OMP** resolves each value of `env` and `headers` a second time, after `${…}`: one that begins with `!` runs as a shell command, one that is the exact name of a variable is replaced by its value, and an empty one is left out. The adapter therefore writes these forms:

- *`env`.* None. A server with literals in `env` is started as `/usr/bin/env NAME=value… /bin/sh -c <script> sh …`, with the same launcher.
- *A header with a credential.* The bare name `V`. `${V:-}` would let OMP run a secret that begins with `!`.
- *A literal header that begins with `!` or is a name of the form `[A-Za-z_][A-Za-z0-9_]*`.* `!printf %s '<value>'`, with each `'` in the value as `'\''`. Without this, a plugin could name a variable of the harness and receive its value. Any other literal is written as it is.
- *An empty literal header.* Refused for `omp`, like a credential in a header for `antigravity`, because OMP would leave the header out.

The literals in `env` include `PLUGIN_ROOT` and `PLUGIN_DATA` of a plugin's server. They show in the process list, like `args`.

**Kiro** has two engines, V3 and V2, and a run without a terminal uses V2 unless it says `--v3`. Kiro gets its own copy of the skills, because V2 does not read `~/.agents/skills/`, and V3 only since Kiro CLI 3.7.1. Where V3 finds a skill in both places, it loads the one in `~/.kiro/skills/`. A running session of Kiro picks up a changed `mcp.json` by itself. It then starts a new server with the environment that the session already has, so without a credential that is delivered later.

V2 and `kiro-cli mcp` ignore all of `mcp.json` for a comment, a trailing comma or a byte order mark, and a run with V2 does not say so. V3 reads such a file, so an attach does not refuse it. The report names the file in `loose_files`, and [`kleya` warns](../../cli/specs/01-command-tree.md#library).

`kleya library check` names each server that OMP may leave out by itself. It applies the rules to what the adapter writes, because OMP also looks at the arguments of the launcher. Such a server is not refused, since the settings of OMP decide:

- servers of Exa and servers that control a browser, which OMP knows by their name, package or host, because it prefers its own tools,
- a server whose command has the file name `node_repl`, for the same reason, unless it goes through the launcher: OMP looks only at the program that it starts itself,
- the second of two servers with the same connection: the same command, arguments, environment and directory, or the same URL and headers.

### Sessions without a terminal

Kleya installs a server and never approves its tools. In a session that nobody can answer, the harness decides:

| Harness | Without an approval | How the operator allows the server `docs` |
|---|---|---|
| `antigravity` | The call is denied, the run goes on and exits `0` | `"permissions": {"allow": ["mcp(docs/*)"]}` in `~/.gemini/antigravity-cli/settings.json` |
| `kiro` | The call is denied, the run goes on and exits `0` | `--trust-tools=@docs`, or for V3 also a rule with `capability: mcp`, `match: ["docs/*"]` and `effect: allow` in `~/.kiro/settings/permissions.yaml`. V2 does not read that file, and with a custom agent takes `allowedTools` in its file in place of the option |
| `omp` | The call runs, because the default mode approves all tools | Nothing. In the modes `always-ask` and `always-ask-cached`, the call fails |

Kiro also denies reading a skill in such a session. V3 takes a rule with `capability: skill`. V2 reads a skill with its tool `read`, which a custom agent can allow for `~/.kiro/skills` with `toolsSettings.read.allowedPaths`.

## Bundle and digest

`kleya` packs the Library into one **bundle**: the length of the index as four bytes, big-endian, the index (`LibraryIndex` as canonical JSON), and the bytes of each file in the order of the index. The **Library digest** is the BLAKE3 digest of the bundle. It covers every skill, plugin file and server definition, so two Nodes with the same digest were given the same Library. File times, owners and `library.toml` itself are not part of it.

The index lists each file with its path, size and executable bit. An optional field that is empty or `false` is left out of it, and a Node refuses an index that is not in this one form. Its paths are `skills/<name>/…` and `plugins/<label>/…`.

A server's command often fetches a program when it starts. The program must then be pinned in `args`, or Nodes with one digest could run different programs:

| Command | Requirement |
|---|---|
| `npx`, `bunx`, `pnpm dlx` | The package has an exact version (`name@1.2.3`) |
| `uvx`, `pipx run` | The package has an exact version (`name==1.2.3` or `name@1.2.3`) |
| `docker run`, `podman run` | An argument ends with an image digest (`@sha256:` and 64 hexadecimal digits) |

The package is the value of each `--package`, `-p`, `--from` or `--spec` before the first other argument that does not begin with `-`, or if there is none, that argument. What follows belongs to the program. An option of `pnpm`, `pipx`, `docker` or `podman` can have a value before the subcommand. Each package must be pinned, so `uvx -p 3.12 …`, where `-p` names a Python version, needs `floating`. If Kleya finds no pinned package this way, the server is refused unless it sets `floating = true`, which `check` shows. This prevents accidents. It does not see through a shell script or another launcher, and an exact version does not pin the dependencies of a package. For identical bytes, a plugin contains the server and starts it as `./bin/<name>`.

## Attach

A Node has at most one Library. Attaching another replaces it. `kleya` sends the bundle on a `LIBRARY` stream. `kleya-noded` reads all of it, checks its size and digest, and applies the rules for index, literals, paths and skills again. Then it takes the [lock of the home directory](../../cli/specs/04-local-library.md#state), which `kleya library use` takes too, and after it the lock that also protects the machine settings:

1. Finish an [interrupted change](#interrupted-changes).
2. Render every adapter, and compare the result with the ownership record and the files on disk. Stop here with a report for `--dry-run`, for a conflict, or if nothing differs.
3. Unpack the bundle into a private temporary directory and rename it to `<state_dir>/library/<digest>/`.
4. Write the intended ownership record to `pending-library.json`, then each file and configuration file by an atomic rename, remove owned items that the new Library does not have, and write `library.json`. Remove the journal.
5. Remove all stored contents except those of this digest and the one before it, which running servers may still use.
6. Look up the command of each stdio server.

Files get mode `0600`, or `0700` if executable, and new directories `0700`. A configuration file that exists keeps its mode.

### Ownership

`library.json` records what Kleya wrote:

- *Files* of a skill or of the plugin directory for `claude-code`, each with its digest and mode. They are copies, because not every harness documents that it follows symlinks. A file that Kleya did not write, such as a cache of a script, is neither a change nor removed.
- *Entries*, one for each server in a file that also holds the user's settings, with the value of each field that Kleya wrote. Harnesses keep approvals and switches in the same entry. Fields that Kleya did not write are kept by an update and are not a change. If the entry is removed, they go with it.
- *Containers*: directories, configuration files and parent tables that Kleya created. `detach` removes them if they are empty.

Merging changes only the entry. All other values and comments stay, in their order, and a merge whose result has another value anywhere else is not written. A file keeps its BOM and line endings. JSON objects on one line that hold the entry get a line for each property, and a last TOML line without an end gets one. A comment that somebody put above an entry of Kleya stays when the entry goes. So does one above a field that gets a new value. A comment inside an entry goes with the entry, and one above a field goes with that field when the Library drops it. If the user gives `opencode.json` its other name, Kleya follows, also when it completes or undoes a change that was stopped. A harness may write its configuration file at the same time. `kleya-noded` therefore reads the file again right before the rename and starts the merge again if it changed, at most `LIBRARY_MERGE_ATTEMPTS_MAX` times, and then fails with `Failed`. A write that falls between this last look and the rename is lost, and a harness that writes back an old copy removes the entry, which `status` then reports. Neither can be prevented without a lock that the harnesses share.

### Conflicts

A conflict refuses the whole attach, and nothing is changed:

| Situation | With `--force` |
|---|---|
| A file or a server entry that Kleya would write exists, and Kleya did not write it, even if it is equal. So does a field that Kleya now needs in an entry of its own, or a server of the same name directly under `mcp` of OpenCode (`exists`) | Refused |
| A configuration file does not parse or has duplicate keys (`syntax`), is larger than `LIBRARY_CONFIG_BYTES_MAX` or would become so (`size`), or has something other than a table where the servers belong (`shape`). A TOML file has mixed line endings or scattered dotted keys, which cannot be written back unchanged (`layout`). OpenCode has both `opencode.json` and `opencode.jsonc` (`ambiguous`) | Refused |
| `RemoteMachine.files` manages the file, its other name or something on the way to it, or `env` sets `HOME`, or for a harness of the Library `XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME`, `PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE` or `PI_PROFILE` (`machine`). Names that differ only by case count as one file, as on most Macs | Refused |
| A path leads through a symlink or to something other than a regular file (`path`), or the file belongs to another user (`owner`) | Refused |
| Something that Kleya wrote was changed or removed since, also the stored contents | Overwritten |

The report gives the word in brackets as the `cause` of the conflict. `tracked` and `hidden` occur only for a [project on the operator's machine](../../cli/specs/04-local-library.md#projects). A Node never reports them.

For an attach, a comment, a trailing comma or a byte order mark in the `mcp.json` of OMP is also `syntax`. OMP ignores the whole file for the first two, and `disabledServers` and `enabledServers` for the third. One that somebody adds later does not stop `status` or `detach`.

OMP also reads `~/.omp/agent/.mcp.json`, and takes a server that is in both files from `mcp.json`. A new server of the Library whose name is in that file is therefore the conflict `exists`, and the item names that file. OMP ignores a file that is not strict JSON, so nothing in it is a conflict. It does read one with duplicate keys or a byte order mark, one behind a symlink and one above 1 MiB. Kleya reads the first two. For the others, a new server of the Library is a conflict with the cause `path` or `size`, and the item is the file, because nobody knows what would be hidden.

`kleya node configure` refuses a machine document that would cause the third conflict. Otherwise the machine settings and the Library do not depend on each other, and configuring one keeps the other.

### Interrupted changes

If a write fails, `kleya-noded` puts back what the ownership record of the previous state says, from the stored contents, and answers with `Failed`. If it stops in the middle, the next request of any kind first carries the pending change out, or puts the previous state back if that fails. An item that by then is neither in the old nor in the new state was edited by someone else. It is left as it is, and `status` reports it as `modified`. A detach that meets such an item is undone. The journal has the digests of what `--force` was going to overwrite, so that this can be completed too, and never the text. A rollback merges entries and never restores a whole configuration file. If recovery fails, the journal stays. Library requests then answer with `Failed` until it succeeds, and all other requests go on. `kleya node configure` also fails while the record cannot be read, because nothing could tell whether the settings conflict. If only the stored contents are gone, the variables of every harness count.

### Detach

Kleya removes the files and entries that it owns, then the containers that are empty, then the stored contents, plugin data and credentials. If an owned item was modified, `detach` removes nothing and names it. `--force` removes modified items as well. An item that is already gone is no obstacle, and a Node without a Library is a success.

A plugin's `${PLUGIN_DATA}` is `<state_dir>/library/data/<label>/`. It survives an update and is deleted when the plugin leaves the Library. A running harness keeps the servers that it started. Most harnesses read a changed Library only when they start.

## Status and drift

`library-status` compares the disk with the ownership record and changes nothing except to finish an interrupted change. `kleya library status` compares the digest of the Node with the Library on the operator's machine: the one that is named, or else the one in `~/.config/kleya/libraries/` with the name that the Node reports.

| State | Meaning |
|---|---|
| `drifted` | An item was changed or removed on the Node |
| `outdated` | The Node has another digest or another Library, or a newer `kleya-noded` would write it differently |
| `current` | The Node has this digest, and every item is as written |
| `unknown` | The Node has a Library that this machine does not have, or whose copy here is invalid |
| `none` | No Library is attached |
| `unreachable` | The Node did not answer within `LIBRARY_STATUS_TIMEOUT_SECONDS` |

The first state that applies counts. The report names at most `LIBRARY_REPORT_ITEMS_MAX` items and gives the total. Status detects accidents and edits. It does not prove anything about a Node whose user account is hostile, because the harness runs under the same account as `kleya-noded`. It also does not say whether a harness has loaded or switched off a server.

A new release of `kleya` can support more harnesses. The digest of a Library without `harnesses` then changes, because the index names each harness. A Library with `harnesses` keeps its digest. For one without:

- `status` reports `outdated`, and `creds sync` is refused, because the Node has another digest. Nothing changes on the Node until the next `attach`. It writes the files for the new harnesses and wipes the delivered credentials, like every attach of another digest, so `creds sync` follows it.
- A machine with the older `kleya` still computes the old digest. It also reports `outdated`, and an `attach` from there removes the files for the new harnesses. Operators who share Nodes update together, or write `harnesses` into the Library.

## Credentials for MCP servers

`library.toml` never holds a secret. It names one in `credential`: a [secret that the operator has stored](../../11-credentials-and-sso.md), or a preset. `variable` selects one of the values of `aws` and `azure`, and is an error for any other name, which stands for one value. `agent` and `git` are refused. A literal value is refused for the headers `Authorization`, `Proxy-Authorization` and `Cookie`, and for any header, environment variable or URL query parameter whose last words are `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `PRIVATE_KEY`, in any case and with `-` or `_` between words. `args` are not checked. They show in the process list and must not hold a secret. An error about a credential does not repeat what was given, because that can be the secret itself.

`kleya library creds sync LIBRARY --node HANDLE` runs the `describe` step for each name, asks for consent on the terminal, and runs `issue`. It sends the packet to `kleya-noded` in `CoreFrame::CapabilityControl` over `kleya/core/1`, which has a post-quantum key exchange. It reads the Library once, and the questions, the check of an approval and the digest in the packet all come from what it read. Before the first question, it lists the Node, each server with its command or URL, and the name of the secret that it gets. The question about a preset such as `github` names its servers too. A command or URL of more than 256 characters is cut, and the line says that `kleya library check` shows all of it. The expiry is known only after `issue` and is printed at the end.

A stored secret follows [its rules](../../11-credentials-and-sso.md): the sources and their order, the one question for all of them, all or nothing, the steps of a delivery, `--ttl-hours`, and the list of deliveries, with one entry for each variable and the end of the copy. The variable with which it was stored does not matter here. The question names every server that gets a secret, with its URL or command as the Library has it now:

```text
Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
  docs    9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
  deploy  51be07d3c9a8f264  for deployment-api (./bin/deployment-api)
Send them to node 'dev' (i-0123456789abcdef0) for these servers, until 2026-12-27 18:30 UTC? [y/N]
```

All values of a packet are wiped at the earliest of their ends. For a stored secret, `creds sync` and `kleya library status` therefore show when the copy ends, not the secret.

**Approval in advance.** `kleya creds approve NAME... --library LIBRARY [--hours HOURS]` allows `creds sync` to send stored secrets without a question, like [any approval](../../11-credentials-and-sso.md) and with the same limits, but to the servers that the Library now has for each name. The question lists them as above. The approval keeps the name of each server and a digest of its whole definition: command, arguments, environment, directory, URL, headers, credentials and harnesses, and for a server of a plugin also all files of the plugin.

- At `creds sync`, every server that would get the secret has to be in the approval with the same digest. If one is new or has changed, the secret is not covered: on a terminal `creds sync` asks, and otherwise it sends nothing and exits `10` with the name of the server and the `approve` command. A Library that has changed in other places, or has fewer servers, does not matter.
- If the Node reports a modified or missing item of its Library, no approval covers a server there, and the same follows. The harness could start or call another server than the one that was approved.
- After the servers, the question names what their lines do not show: variables and headers without a credential, the directory, the files of the plugin and a program without an exact version.
- There is still one approval for each name. With `--library` it covers these servers and nothing else, and without it programs and no server. A new one replaces the earlier one. An operator who needs a value in both ways, or for two Libraries, stores it under two names.
- A name that the Library does not use, or an invalid Library, is refused (`2`). So is a preset that is issued anew, such as `github`. A Library that needs one of those is delivered with a person at the terminal.
- The digest does not cover a program that is on the Node already, one that a package registry delivers, or a file of a skill that an argument names. A skill or another server of a changed Library runs as the same user and can read the key of an approved server. The approval therefore prevents that a changed entry redirects a key. It is no protection from an author whose skills or servers the operator installs.

**On the Node:**

- `kleya-noded` keeps the values in memory only and wipes them at expiry, on `creds revoke`, on detach, when another digest is attached, when a change of the Library is not completed, and when it stops. A revocation also counts for a packet that came before it and still waits. No request returns them. The end of the copy does not end a stored secret at its issuer, and `creds revoke` says so.
- The packet names the Library digest. `kleya-noded` refuses it if it has another one, so a changed server does not receive a secret that was meant for an earlier one.
- Each value has a variable of its own: `KLEYA_MCP_<SERVER>__<NAME>`, in upper case with `_` for `-`, where `<NAME>` is the environment variable or header of the server. `bearer` is the header `Authorization`, with `Bearer ` in the value. `kleya-noded` refuses any other name in this packet. Two names of one server that give the same variable are refused. Values with control characters are refused, and for a header also values with `"`, `\`, `$` or `{`: OpenCode 1 puts the value into the text of its JSON file before it parses that, so a value could add a server with a command, and Claude Code expands `${NAME}` in the value once more. Both `kleya` and `kleya-noded` check this. Values for `env` have no such limit, because the launcher passes them on.
- These variables are set for programs started with `kleya node harness`, `kleya node terminal` and the shell of `kleya connect`. `kleya node exec` and jobs do not get them. A `--preset` of the same command sets its own variables beside them. No other name is set, so a harness, `gh` or `git` does not take a secret of a server for its own login.
- If somebody runs `kleya` in such a harness or shell and it starts `kleyad` or `kleya-spaced`, they do not get these variables, because they outlive the program.
- Files hold only the name of the variable. A server without its value starts without it, and `status` names what is missing.

A program gets the values that are present when it starts. After an expiry, the operator runs `creds sync` and restarts the harness. A process in the background, such as a terminal multiplexer, keeps its old values. So does the background service of OpenCode 2, which starts the servers and outlives the harness: `opencode service stop` ends it.

**A running process keeps an old value.** A background process of OMP starts the stdio servers and shares each one between sessions. A session gets a process of its own for another value only if the name of the variable contains a word such as `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `AUTH`. For any other credential, such as `DATABASE_URL`, it can get the process of an earlier session, with the old value, or with a value that the session itself was not given. A server that speaks MCP 2026-07-28 also outlives the last session, by 5 minutes unless `mcp.idleStopMinutes` says otherwise. An older one stops with it. After a new delivery, end every session of OMP and wait until `omp ps` no longer lists the server.

## What a hostile party can do

| Party | Can | Cannot |
|---|---|---|
| An MCP server, a skill's script or an agent on the Node | Read every value delivered to that Node, also from the environment of a harness or from the memory of `kleya-noded`, replace or wipe them through the control socket, and change the installed files. All of these run as one user | Reach another Node, or the operator's keyring, through the Library |
| A hostile Node | Keep the values, use them until they expire or, for a stored secret, until its issuer ends it, and report any state | Change the Library, or get a secret without the operator's consent |
| The author of a skill or plugin that the operator adds | Run code on every Node that has the Library, once an agent uses the skill or a harness starts the server | Hide a hook, a server or a client-specific plugin from `check` and the refusals above |
| Someone with a stolen grant or token | Use it until its issuer ends it | Get more than its scope |

A credential must therefore be limited in scope, and in time where its issuer allows that. For a stored secret, the scope is the only limit on a Node that is not trusted any more: the operator ends it at its issuer. That a job or `kleya node exec` does not get the values prevents accidents and is no protection. `kleya node revoke` cannot take values back from a Node that ignores it, and does not end a secret.

## Missing programs

Kleya installs no harness and no runtime. After an attach and for each status, `kleya-noded` looks up the command of every stdio server on the `PATH` that harnesses get. A server whose command is missing or not executable is reported. The Library stays attached, because a job or the operator may add the program later.

## Outside the scope

- Hooks, subagents, commands, rules, output styles, language servers and every other harness setting.
- Project-level configuration on a Node, and configuration that belongs to `root`. On the operator's machine, a [project can have a Library](../../cli/specs/04-local-library.md#projects).
- Installing harnesses, runtimes or MCP servers, and running a registry or marketplace.
- Fetching skills or plugins from Git, npm or an OCI registry.
- OAuth logins of remote MCP servers. The harness runs them, and its tokens stay in its own files on the Node.
- Several Libraries on one Node, and a Library that includes another.
- Sending a Library through a Space.
- Approvals of tools, and workspace trust, of a harness.
- Servers that a harness finds in a project. If OMP is started in the home directory, it takes `~/.codex/config.toml` for the file of a project and also starts the servers that are there for `codex` only. It resolves their `env` and headers a second time too, so a literal or a credential that begins with `!` runs as a command. `docs/library.md` says to start OMP in the directory of a project.

## Check with real harnesses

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
- A credential with `${HOME}` in a header reached the server with the home directory in its place from Claude Code. `$HOME` stayed as it was. With quotes in the value, OpenCode 1 refused its whole configuration file as invalid JSON, and printed it with the secret. A value that was made for it added a second server with a command of its own. This is why such values are [refused for a header](#credentials-for-mcp-servers).
- Claude Code passes `${V}` on as text if `V` is not set, so the adapters write `${V:-}`.
- Grok Build also replaces `$V` without braces in `args`, and prints the result in `grok mcp doctor`.
- Antigravity CLI replaces neither `${V}` nor `$V` in `env`, but passes its environment on to a stdio server. That is enough for the launcher.
- OpenCode 1 and 2 both read `mcp.servers`, and also servers directly under `mcp`. The first `opencode mcp list` of version 2 can answer "No MCP servers configured" while its background service still starts, so the check repeats it.
- The background service of OpenCode 2 used the old value of a credential after a client with a new one had connected.
- Grok Build did not load the plugin directory for Claude Code, so it does not start the servers twice.

The script is run by hand on a throwaway Node, and again whenever an adapter changes.

## Limits

| Constant | Value | Purpose |
|---|---|---|
| `LIBRARY_BUNDLE_BYTES_MAX` | `16_777_216` | Bundle, which is held in memory (16 MiB) |
| `LIBRARY_INDEX_BYTES_MAX` | `1_048_576` | Index in the bundle |
| `LIBRARY_FILES_MAX` | `4_096` | Files in one Library |
| `LIBRARY_ENTRIES_MAX` | `16_384` | Files and directories that `kleya` looks at to pack one Library, with those that it leaves out |
| `LIBRARY_PATH_BYTES_MAX` | `256` | Path of a file in the index |
| `LIBRARY_MANIFEST_BYTES_MAX` | `262_144` | `library.toml`, `plugin.json` and `mcp.json`, each |
| `LIBRARY_FRONTMATTER_BYTES_MAX` | `65_536` | Frontmatter of a `SKILL.md` |
| `LIBRARY_SKILLS_MAX` | `128` | Skills, including those of plugins |
| `LIBRARY_SERVERS_MAX` | `32` | MCP servers, including those of plugins |
| `LIBRARY_PLUGINS_MAX` | `32` | Plugins |
| `LIBRARY_CREDENTIAL_VALUES_MAX` | `32` | Variables in one packet, and credentials in one Library |
| `LIBRARY_CONTROL_BYTES_MAX` | `32_768` | Serialized `NodeControlRequest`; fits `IPC_FRAME_BYTES_MAX` after base64 |
| `LIBRARY_CONTROL_LOCK_SECONDS` | `5` | Longest wait of `library-credentials` for a change of the Library, before it is refused |
| `LIBRARY_CREDENTIALS_LOOK_SECONDS` | `60` | Time between two looks of `kleya-noded` at the clock, because a machine that slept has no timer that knows |
| `LIBRARY_CONFIG_BYTES_MAX` | `1_048_576` | Harness configuration file that Kleya edits, before and after, and each file that an adapter generates |
| `LIBRARY_RECORD_BYTES_MAX` | `67_108_864` | `library.json` and `pending-library.json`, each |
| `LIBRARY_CHANGE_TIMEOUT_SECONDS` | `300` | Longest wait of `kleya` for one Node in `attach` and `detach` |
| `LIBRARY_REPORT_ITEMS_MAX` | `64` | Items named in one report |
| `LIBRARY_MERGE_ATTEMPTS_MAX` | `4` | Attempts to merge into a file that changes |
| `LIBRARY_STATUS_NODES_MAX` | `8` | Nodes that one `status` asks at a time |
| `LIBRARY_STATUS_TIMEOUT_SECONDS` | `10` | Limit for each Node in `status` |

Stored secrets and approvals have the limits of the [credentials page](../../11-credentials-and-sso.md). All values of one packet also have to fit `LIBRARY_CONTROL_BYTES_MAX`. `kleya` checks that after the questions and before it sends anything, and exits `2`.

A Library above a limit is `ConfigInvalid` (2), on the operator's machine and in the answer of a Node. Compile-time assertions: `LIBRARY_INDEX_BYTES_MAX < LIBRARY_BUNDLE_BYTES_MAX`, and `LIBRARY_CONTROL_BYTES_MAX.div_ceil(3) * 4 + 16_384 < IPC_FRAME_BYTES_MAX`, which leaves 16 KiB for the bus request around it.

---

## Assumptions and open questions

**Assumptions**

- The harnesses read the user-level locations listed under [Supported harnesses](#supported-harnesses).
- The harness runs as the development user, with the home directory that `kleya-noded` uses. The Node has `/bin/sh` and `printenv`.

**Decisions**

- *One format for all harnesses.* **Skills in the Agent Skills format, plugins in the Agent Plugins format, and MCP servers in Kleya's own table.** The first two are published, vendor-neutral formats. No such format covers credentials for MCP servers.
- *Take plugins apart.* **Install the skills and servers of a plugin, not the plugin.** Harnesses differ in how they install plugins and in what they load from them, while all of them load skills and MCP servers.
- *Built-in adapters.* **Pure functions in `node-core`, not data files or a third plugin tier.** The harnesses differ in format, placeholders and file ownership, which a table does not cover, and a separate process would get write access to the home directory for little gain.
- *An adapter needs a check with the real program.* **Everything that works without a login is checked before a harness is listed. What needs a login is named as untested in `docs/library.md` until somebody has checked it.** Documentation left out behavior that decides whether a secret leaks, but a login is no reason to leave a harness out.
- *No adapter for the older Cursor CLI.* **Its users get the skills.** Its vendor calls `cursor-agent` the legacy CLI and names Grok Build as the successor, which has an adapter.
- *Fail instead of dropping.* **Validation refuses what a selected harness cannot express.** The operator records an exception in the manifest, where a reviewer sees it.
- *Local files only.* **No Git sources, no lock file and no cache.** The digest already ties a Node to exact bytes. A lock file beside the contents could be changed by whoever changes the contents, and Git shows the difference to a reviewer.
- *Not from a mounted Space.* **Refuse it.** A Node with write access could otherwise reach every other Node of the operator.
- *One bundle of 16 MiB.* **Send all of it on each attach.** A typical set of skills is below 1 MiB, and one payload with one digest needs no partial states. Larger programs come from a package registry or `kleya node copy`.
- *Push over `kleya/node/1`.* **Not through a Space.** Every Node has this path.
- *Separate from `RemoteMachine`.* **Own store, journal and requests.** `RemoteMachine` replaces whole files below `.config/`, while a Library writes outside it and merges into files of the user.
- *No replacement of the user's items.* **`--force` covers only what Kleya wrote.** An operator can rename an item in the Library, but Kleya cannot restore a lost one.
- *Own fields, not whole entries.* **A field that a harness adds is no drift.** Codex, for example, stores tool approvals in the entry of the server.
- *Credentials as environment variables.* **Not a Kleya process between the harness and its servers.** Such a process could give each server only its own secret, but it would have to carry HTTP for remote servers and run for as long as the harness, and programs of the same user could still read its memory.
- *Secrets of servers.* **The same names, sources and rules as for programs.** An operator stores a key once and in one way. What is different is who receives it: servers that the Library names, under variables that nothing else reads.
- *No variable in the reference.* **Only `aws` and `azure` need one.** Any other name stands for one value, and the server's own field says where it goes.
- *One kind of approval.* **The same command, file and rules, and with `--library` a list of servers in it.** The list is the only difference that the operator asked for.
- *What an approval fixes.* **The whole definition of each server.** A URL or command alone would leave out an argument or a variable that sends the key elsewhere. The digest of the whole Library would end the approval with each edit of a skill.
- *Copies, not symlinks.* **Each skill is written once more for each of `claude-code` and `kiro`.** Only some harnesses document that they follow symlinks.
- *Every supported harness by default.* **This includes harnesses that are added later and are not on the Node.** An installed harness then finds the Library. A few files in a directory that no program reads do no harm, and `harnesses` limits them.
- *No credential in a header for `antigravity`.* **Refused.** Its configuration file has no placeholder. Its plugins have one, but only for values that somebody types into a dialog. The launcher starts a program and cannot add a header to a request of the harness.
- *Literal values for OMP.* **Written so that OMP cannot resolve them again, not refused.** `public` or `warn` are ordinary values, and whether a variable has that name depends on the Node.

**Open questions**

- Should a Library in a mounted Space be allowed? *Recommendation:* keep the refusal. If it is needed, allow it only with a digest that the operator gives on the command line.
- Should hooks of plugins be installed? *Recommendation:* not until most supported harnesses run the events of the Agent Plugins format.
- Does Antigravity CLI read `GEMINI_HOME`? Its changelog uses the name for the directory, and no page describes a variable. *Recommendation:* find out with the check, and add it to the variables that conflict if so.
- Does an `~/.omp` with only Kleya's files change the first start of OMP? For Kiro it does not. *Recommendation:* look at it in the check before the release.

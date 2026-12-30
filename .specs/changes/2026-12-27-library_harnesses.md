# Change: Serve OMP and Kiro from a Library, and complete Antigravity

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** nodes, cli

A Library will also install its skills and MCP servers for OMP (`omp`) and Kiro CLI (`kiro`). Each gets an adapter like those that exist. For Antigravity CLI, this change settles that a header with a credential stays refused, names the alternative in the message, and adds what a session without a terminal needs. A harness that shows its behaviour only after a login will be listed with what is untested, not left out.

> **State on 2026-12-30.** Everything here is built, and all blocks are applied to the canonical pages, except for one thing: `tools/library-harness-check` has no login for Antigravity CLI, so nobody has run the check with one. This document stays open until then.

---

## Motivation

A Library serves five harnesses. Operators also use OMP and Kiro CLI on Nodes. Both read `~/.agents/skills/`, so they get the skills of an attached Library already, but none of its MCP servers. The operator has to add these by hand on every Node, and `kleya library status` cannot report drift in them.

Antigravity CLI has an adapter, but its spec leaves open whether a header can carry a credential, and nobody has seen it use a skill of a Library. The rule that a harness is listed only after a check with the real program would keep out every harness that does nothing before a login.

---

## Affected spec pages

The page [`06-library.md`](../nodes/specs/06-library.md) did not exist when this was written. Its text was a block of [Attach a Library of skills, MCP servers and plugins to Nodes](merged/2026-12-26-node_library.md), which is accepted. The quotes below are from that block as it is on the branch `feat/library-attach` (commit `141f039`, pull request 107), and so is the code that this document names. The merge of that document creates the page before this one changes it.

| Canonical page | Nature of change |
|---|---|
| `.specs/nodes/specs/06-library.md` | Two harnesses, their placeholders and limits, harness-specific rules, sessions without a terminal, two Decisions changed, three added |
| [`08-testing.md`](../08-testing.md) | Coverage of the new adapters |
| [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) | Two values in `HarnessId` |

The schema of the CLI refers to `HarnessId` and needs no change. User documentation changes with the code: [`docs/library.md`](../../docs/library.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md) with its `evals/evals.json`, and [`tools/library-harness-check/README.md`](../../tools/library-harness-check/README.md).

---

## Proposed changes

### `.specs/nodes/specs/06-library.md` → Supported harnesses (Modify)

In the table of places, after the row `antigravity`:

> | `kiro` | `~/.kiro/skills/<name>/` | `mcpServers.<name>` in `~/.kiro/settings/mcp.json` |
> | `omp` | `~/.agents/skills/<name>/` | `mcpServers.<name>` in `~/.omp/agent/mcp.json` |

In the table of forms, current text:

> | `antigravity` | `command`, `args`, `env` | `serverUrl`, `headers` | Refused |

Becomes:

> | `antigravity` | `command`, `args`, `env` | `serverUrl`, `headers` | Refused |
> | `kiro` | `command`, `args`, `env` | `url`, `headers` | `${V}` |
> | `omp` | `type = "stdio"`, `command`, `args` | `type = "http"`, `url`, `headers` | `V` |

After the paragraph that begins with "`V` is a variable of the Library":

> Without the credential, Kiro sends the text `${V}` in the header, and OMP the text `V`. Neither text is a secret.

In the paragraph "Launcher", current text:

> in the same form for every harness:

Becomes:

> in the same form for every harness, except that OMP gets `/usr/bin/env` before it for a server with literals in `env`:

After that paragraph and its explanation:

> **OMP** resolves each value of `env` and `headers` a second time, after `${…}`: one that begins with `!` runs as a shell command, one that is the exact name of a variable is replaced by its value, and an empty one is left out. The adapter therefore writes these forms:
>
> - *`env`.* None. A server with literals in `env` is started as `/usr/bin/env NAME=value… /bin/sh -c <script> sh …`, with the same launcher.
> - *A header with a credential.* The bare name `V`. `${V:-}` would let OMP run a secret that begins with `!`.
> - *A literal header that begins with `!` or is a name of the form `[A-Za-z_][A-Za-z0-9_]*`.* `!printf %s '<value>'`, with each `'` in the value as `'\''`. Without this, a plugin could name a variable of the harness and receive its value. Any other literal is written as it is.
> - *An empty literal header.* Refused for `omp`, like a credential in a header for `antigravity`, because OMP would leave the header out.
>
> The literals in `env` include `PLUGIN_ROOT` and `PLUGIN_DATA` of a plugin's server. They show in the process list, like `args`.
>
> **Kiro** has two engines, V3 and V2, and a run without a terminal uses V2 unless it says `--v3`. Kiro gets its own copy of the skills, because V2 does not read `~/.agents/skills/`, and V3 only since Kiro CLI 3.7.1. Where V3 finds a skill in both places, it loads the one in `~/.kiro/skills/`. A running session of Kiro picks up a changed `mcp.json` by itself. It then starts a new server with the environment that the session already has, so without a credential that is delivered later.
>
> V2 and `kiro-cli mcp` ignore all of `mcp.json` for a comment, a trailing comma or a byte order mark, and a run with V2 does not say so. V3 reads such a file, so an attach does not refuse it, and `docs/library.md` names the difference.
>
> `kleya library check` names each server that OMP may leave out by itself. It applies the rules to what the adapter writes, because OMP also looks at the arguments of the launcher. Such a server is not refused, since the settings of OMP decide:
>
> - servers of Exa and servers that control a browser, which OMP knows by their name, package or host, because it prefers its own tools,
> - a server whose command has the file name `node_repl`, for the same reason, unless it goes through the launcher: OMP looks only at the program that it starts itself,
> - the second of two servers with the same connection: the same command, arguments, environment and directory, or the same URL and headers.

### `.specs/nodes/specs/06-library.md` → Supported harnesses → Sessions without a terminal (Add)

> ### Sessions without a terminal
>
> Kleya installs a server and never approves its tools. In a session that nobody can answer, the harness decides:
>
> | Harness | Without an approval | How the operator allows the server `docs` |
> |---|---|---|
> | `antigravity` | The call is denied, the run goes on and exits `0` | `"permissions": {"allow": ["mcp(docs/*)"]}` in `~/.gemini/antigravity-cli/settings.json` |
> | `kiro` | The call is denied, the run goes on and exits `0` | `--trust-tools=@docs`, or for V3 also a rule with `capability: mcp`, `match: ["docs/*"]` and `effect: allow` in `~/.kiro/settings/permissions.yaml`. V2 does not read that file, and with a custom agent takes `allowedTools` in its file in place of the option |
> | `omp` | The call runs, because the default mode approves all tools | Nothing. In the modes `always-ask` and `always-ask-cached`, the call fails |
>
> Kiro also denies reading a skill in such a session. V3 takes a rule with `capability: skill`. V2 reads a skill with its tool `read`, which a custom agent can allow for `~/.kiro/skills` with `toolsSettings.read.allowedPaths`.

### `.specs/nodes/specs/06-library.md` → Attach → Conflicts (Modify)

Current text:

> or for a harness of the Library `XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `GROK_HOME` (`machine`).

Becomes:

> or for a harness of the Library `XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME`, `PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE` or `PI_PROFILE` (`machine`).

After the sentence on the `cause` of a conflict:

> For an attach, a comment, a trailing comma or a byte order mark in the `mcp.json` of OMP is also `syntax`. OMP ignores the whole file for the first two, and `disabledServers` and `enabledServers` for the third. One that somebody adds later does not stop `status` or `detach`.
>
> OMP also reads `~/.omp/agent/.mcp.json`, and takes a server that is in both files from `mcp.json`. A new server of the Library whose name is in that file is therefore the conflict `exists`, and the item names that file. OMP ignores a file that is not strict JSON, so nothing in it is a conflict. It does read one with duplicate keys or a byte order mark, one behind a symlink and one above 1 MiB. Kleya reads the first two. For the others, a new server of the Library is a conflict with the cause `path` or `size`, and the item is the file, because nobody knows what would be hidden.

### `.specs/nodes/specs/06-library.md` → Status and drift (Add)

After the table of states:

> A new release of `kleya` can support more harnesses. The digest of a Library without `harnesses` then changes, because the index names each harness. A Library with `harnesses` keeps its digest. For one without:
>
> - `status` reports `outdated`, and `creds sync` is refused, because the Node has another digest. Nothing changes on the Node until the next `attach`. It writes the files for the new harnesses and wipes the delivered credentials, like every attach of another digest, so `creds sync` follows it.
> - A machine with the older `kleya` still computes the old digest. It also reports `outdated`, and an `attach` from there removes the files for the new harnesses. Operators who share Nodes update together, or write `harnesses` into the Library.

### `.specs/nodes/specs/06-library.md` → Credentials for MCP servers (Add)

At the end of the section:

> **A running process keeps an old value.** A background process of OMP starts the stdio servers and shares each one between sessions. A session gets a process of its own for another value only if the name of the variable contains a word such as `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `AUTH`. For any other credential, such as `DATABASE_URL`, it can get the process of an earlier session, with the old value, or with a value that the session itself was not given. A server that speaks MCP 2026-07-28 also outlives the last session, by 5 minutes unless `mcp.idleStopMinutes` says otherwise. An older one stops with it. After a new delivery, end every session of OMP and wait until `omp ps` no longer lists the server.

### `.specs/nodes/specs/06-library.md` → Outside the scope (Add)

> - Approvals of tools, and workspace trust, of a harness.
> - Servers that a harness finds in a project. If OMP is started in the home directory, it takes `~/.codex/config.toml` for the file of a project and also starts the servers that are there for `codex` only. It resolves their `env` and headers a second time too, so a literal or a credential that begins with `!` runs as a command. `docs/library.md` says to start OMP in the directory of a project.

### `.specs/nodes/specs/06-library.md` → Decisions (Modify)

Current text:

> - *An adapter needs a check with the real program.* **No harness is listed before its adapter has started a stdio and an HTTP server in it.** Documentation left out behavior that decides whether a secret leaks.

Becomes:

> - *An adapter needs a check with the real program.* **Everything that works without a login is checked before a harness is listed. What needs a login is named as untested in `docs/library.md` until somebody has checked it.** Documentation left out behavior that decides whether a secret leaks, but a login is no reason to leave a harness out.

Current text:

> - *Copies, not symlinks.* **Each skill is written twice if `claude-code` is selected.** Only some harnesses document that they follow symlinks.

Becomes:

> - *Copies, not symlinks.* **Each skill is written once more for each of `claude-code` and `kiro`.** Only some harnesses document that they follow symlinks.

Add:

> - *Every supported harness by default.* **This includes harnesses that are added later and are not on the Node.** An installed harness then finds the Library. A few files in a directory that no program reads do no harm, and `harnesses` limits them.
> - *No credential in a header for `antigravity`.* **Refused.** Its configuration file has no placeholder. Its plugins have one, but only for values that somebody types into a dialog. The launcher starts a program and cannot add a header to a request of the harness.
> - *Literal values for OMP.* **Written so that OMP cannot resolve them again, not refused.** `public` or `warn` are ordinary values, and whether a variable has that name depends on the Node.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the adapters for `omp` and `kiro` with the snapshots of the other harnesses. For `omp`, resolve each rendered value by its rules, with variables set that have the names of the literals: `public`, `!id`, `it's` and an empty value in `env` arrive as they were written, `PLUGIN_ROOT` of a plugin's server arrives, and an empty literal header is refused. A secret that begins with `!` is never in a place where it would run.
> - Verify that a comment, a trailing comma or a byte order mark in `~/.omp/agent/mcp.json` is the conflict `syntax` for an attach, and that `status` and `detach` still work if it was added later. Verify that each variable that moves a harness's directory conflicts with a Library for that harness only, and that a Library without `harnesses` from the release before is `outdated`, and gets no credentials, until the next `attach`.

---

## Type changes

Change to `.specs/nodes/specs/canonical-types.schema.json`:

```json
{
  "$defs": {
    "HarnessId": {"$comment": "Adds omp and kiro.", "enum": ["claude-code", "codex", "opencode", "grok", "antigravity", "omp", "kiro"]}
  }
}
```

---

## Implementation notes

### What does not change

- **Commands.** `kleya library check` prints a row for each harness of the Library, and `status` and `detach` work on the ownership record, which names no harness.
- **`kleya node harness`.** It starts any program and has no list of harnesses.
- **The bootstrap.** It installs Claude Code and Codex. The installers of `omp`, `kiro-cli` and `agy` write to `~/.local/bin`, which is on the `PATH` of programs on a Node.
- **Protocol.** Requests and frames stay as they are. An older `kleya-noded` refuses an index with an unknown harness as `Invalid` (exit `2`), and nothing is changed. [`docs/troubleshooting.md`](../../docs/troubleshooting.md) will say that the Node needs an update, or the Library a `harnesses` list without the new names.
- **The ownership record.** `library.json` gets no new value, so an older `kleya-noded` still reads it. After a downgrade, it takes stored contents whose index names `omp` or `kiro` for damaged, so `status` reports `drifted`. `detach` still works, and so does an `attach` of a Library without the new names.

### Order of work

All three follow pull request 107. PR 2 builds on PR 1. PR 3 changes the check and the docs of both, so it comes last. PRs 1 and 2 belong in one release, so that the digest of a Library without `harnesses` changes once.

| PR | Content | Tested by |
|---|---|---|
| 1. OMP | `HarnessId::Omp` and its adapter, the strict check of its `mcp.json`, several directory variables for one harness, the notes of `check`, docs and skill, with the list of what is untested | Snapshots, merge tests, `library-harness-check` without a login |
| 2. Kiro | `HarnessId::Kiro` and its adapter with its own skills directory, docs and skill | Snapshots, `library-harness-check` as far as it goes without a login |
| 3. Antigravity and logins | The new message, sessions without a terminal in the docs, `--login` in `library-harness-check` for Antigravity, and what a run with a login finds | Unit test of the message; a run with a login by the operator |

### Code

- [`crates/node-core/src/library/names.rs`](../../crates/node-core/src/library/names.rs) — `HarnessId` and `ALL`, in the order of the names: `kiro` and `omp` come between `grok` and `opencode`.
- [`crates/node-core/src/library/harness/mod.rs`](../../crates/node-core/src/library/harness/mod.rs) — `skills_directory`, `servers_file` and `config_names`. `render` copies the skills to `.claude/skills` only for `claude-code`; it will copy them to each `skills_directory` of a selected harness, and to `.agents/skills` always. `directory_variable` returns one name or none and becomes `directory_variables`, a list. Both new adapters use `ConfigFormat::Jsonc`. `ConfigTable` gets a field that says whether the harness reads strict JSON only, which is true for `omp`. `ConfigFormat` gets no new variant, because `library.json` stores it: an older `kleya-noded` could not read the record, and a comment added later would block `detach`.
- [`crates/node-core/src/library/harness/launcher.rs`](../../crates/node-core/src/library/harness/launcher.rs) — for `omp`, a server with literals in `env` always goes through `launch`, also without a credential or a `cwd`. The adapter then puts `/usr/bin/env`, the literals and `/bin/sh` in front of its arguments and writes no `env`. The value of a credential for a header is always the whole value (`Bearer …` included), so a bare name is enough.
- [`crates/node-core/src/library/server.rs`](../../crates/node-core/src/library/server.rs) — `check_harnesses` has the message for `antigravity`. It becomes: "antigravity reads only literal headers and cannot use a credential here. Leave it out with harnesses, or give it a server with a command, which gets the credential in env". The refusal of an empty literal header for `omp` is new here (PR 1).
- `crates/node-core/src/library/machine.rs` — `moved` uses the list of variables. `kleya launch` and the Node share it.
- `crates/library-store/src/plan.rs` (until the [move of the store](merged/2026-12-27-library_use.md#order-of-work) `crates/node-daemon/src/library/plan.rs`) — `config_record` refuses a file that is not strict JSON if the table asks for it. An empty file stays allowed.
- `crates/node-core/src/library/harness/omp.rs` — the adapter, and the notes on servers that OMP leaves out, which need the rendered entries. [`show.rs`](../../crates/kleya-cli/src/library/show.rs) in `kleya-cli` adds them to the others. The names and patterns are `BROWSER_MCP_NAMES`, `BROWSER_MCP_PKG_PATTERN`, `BROWSER_MCP_URL_PATTERN` and `isExaMCPServer` in [config.ts][omp-config], `isSameMCPConnection` in [mcp.ts][omp-connection], and `CODEX_NODE_REPL` in [transforms.ts][omp-transforms]. `kleya` copies them, so a later OMP can differ.

### Check with real harnesses

[`tools/library-harness-check/`](../../tools/library-harness-check/README.md) gets `omp` and `kiro`. This is the plan for each harness. It was written before any of these programs had run, and expected the list of Kiro to work without a login:

| Harness | Without a login | Only with a login |
|---|---|---|
| OMP | `omp read mcp://` waits for all configured servers, and `omp read skill://<name>` loads a skill. By its source, neither needs a model | A tool call in `omp -p` |
| Kiro | Only that the files are removed again and that no value runs. The program is taken from its archive, because the installer edits the startup files of the shell | `kiro-cli mcp list`, which shows that the file is read. Values that servers get, skills, both engines: `kiro-cli chat --no-interactive --require-mcp-startup` with `--v3` and with `--v2` |
| Antigravity | As today: `agy mcp list` and `agy -p`, which starts the servers | Skills, and a tool call with and without a permission rule |

Kiro has two ways to log in for the check, `--login` with a key and `--stored-login` with the login of the machine. [Check with a logged-in Kiro CLI that it understands a Library](merged/2026-12-28-library_kiro_checks.md) describes both, and what they showed. For Antigravity, a login is still to be written, and will also write `"modelProvider": "gemini"` to the settings of the test.

Results of 2026-12-27, on a throwaway Node with Amazon Linux 2023 on arm64, with the pinned programs and without a login:

| Harness | Result |
|---|---|
| OMP 19.8.14 | Every point is `ok`: hostile values over stdio, stdio of a plugin, literal headers, credentials in headers, both skills, the settings after the detach, and no value ran as shell text. A tool call by a model is not checked |
| Kiro CLI 3.14.0 | The settings after the detach are `ok`, and no value ran as shell text. `kiro-cli mcp list global` answers `error: You are not logged in, please log in with kiro-cli login`. The check says `not checked, needs a login` for this answer, and counts only another reason as a failure |

Results of 2026-12-28 for Kiro CLI 3.14.0 with a login, on macOS 27 with arm64, with V3 and V2: Kiro reads what Kleya writes, and every value arrives as it was written. The [table of statements](merged/2026-12-28-library_kiro_checks.md#results) has the details and the differences between the engines.

### Behaviour of the harnesses

Read on 2026-12-27, for the current versions: OMP 19.8.14 (24 December 2026), Kiro CLI 3.14.0 (22 December 2026) and Antigravity CLI 1.6.4 (the version that its [install script](https://antigravity.google/cli/install.sh) finds; the changelog on the website ends at 1.5.30). Statements with "package" come from the published [Kiro CLI 3.14.0 for Linux arm64](https://prod.download.cli.kiro.dev/stable/3.14.0/kirocli-aarch64-linux.zip), read as a file and not run. The pages of Antigravity have no date.

| Subject | OMP | Kiro CLI | Antigravity CLI |
|---|---|---|---|
| Skills | `~/.agents/skills` with priority 70, after `~/.omp/agent/skills` with 100. `~/.claude/skills` in the home directory is not read ([skills][omp-skills]) | `~/.kiro/skills`, which wins, and from 3.7.1 `~/.agents/skills`. Seen: V2 reads only the first. `~/.claude/skills` is not named ([skills, 22 December][kiro-skills]) | `~/.gemini/config/skills`, which wins, `~/.agents/skills`, `~/.gemini/skills` and `~/.gemini/antigravity-cli/skills` ([discovery][agy-discovery]) |
| `SKILL.md` | `name` defaults to the directory, `description` is not required there | `name` (64 characters, that of the directory) and `description` (1,024) are required. The CLI replaces `$ARGUMENTS`, `${@}` and `${1}` to `${10}` in the text | `description` is required ([skills][agy-skills]) |
| MCP file | JSON without comments, also `~/.omp/agent/.mcp.json`, where `mcp.json` wins ([MCP][omp-mcp]) | JSON ([MCP, 25 December][kiro-mcp]). Seen: V3 accepts comments, trailing commas and a byte order mark. V2 ignores the whole file for each of them | JSON ([MCP][agy-mcp]) |
| Transports | stdio, Streamable HTTP, SSE | stdio, HTTP | stdio, Streamable HTTP |
| Placeholders | `${V}` and `${V:-default}` in every string. An unset `${V}` stays. Then, for `env` and `headers`, the second resolution above ([resolve-config-value.ts][omp-resolve], [helpers.ts][omp-helpers]) | `${V}`, documented for `env` and `headers`. Seen for both engines in headers: replaced once, and left if `V` is unset. V3 also leaves it for a value that begins with `()`. Package: V2 also knows `${env:V}` | None in this file. In a plugin, `${V}` for values asked for in a dialog ([build plugins][agy-build]) |
| Environment of a stdio server | That of the session that started the shared process, with `env` on top ([MCP][omp-mcp]) | Seen for both engines: that of the session, with `env` on top. V3 drops a variable whose value begins with `()` | That of the session (check of 27 December 2026) |
| Names | Up to 100 characters | A tool is `mcp_<server>_<tool>` with `_` for `-`, cut at 64 characters (package). Seen: of several tools with one name, V2 offers only one | A plugin's server is `<plugin>_<server>` ([plugins][agy-plugins]) |
| Servers of other harnesses | Only those of a project, by name once | None found | Only when the user runs an import |
| Plugins | Agent Plugins, Claude's format, and extensions in TypeScript | Powers: Agent Plugins with keywords, hooks and steering ([powers, 8 December][kiro-powers]) | Own format and Agent Plugins |
| Moves the directory | `PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE`, `PI_PROFILE` ([environment][omp-env]) | `KIRO_HOME` ([configuration, 12 November][kiro-config]) | None documented |
| Installation on Linux, arm64 and x86_64 | `curl -fsSL https://omp.sh/install \| sh` ([script](https://omp.sh/install)) | `curl -fsSL https://cli.kiro.dev/install \| bash`, or the RPM repository for Amazon Linux 2023 ([installation, 3 December][kiro-install]) | `curl -fsSL https://antigravity.google/cli/install.sh \| bash`, glibc only ([quickstart][agy-start]) |
| Login without a browser | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and others | `KIRO_API_KEY` for `--no-interactive`; `kiro-cli login --use-device-flow` for the terminal ([authentication, 16 December][kiro-auth]) | `GEMINI_API_KEY`, only with `"modelProvider": "gemini"` in its settings; `agy login --no-browser` ([authentication][agy-auth]) |
| Approval | Default `yolo` ([approval][omp-approval]) | Every question is a denial without a terminal ([permissions, 25 December][kiro-permissions]), seen for tools of a server and for skills. User-level servers do not wait for workspace trust in the CLI | "Ask", a soft denial with `-p` ([headless][agy-headless]) |

A plugin of the Library maps to skills and servers in all three. Hooks, keywords and steering of a power, extensions of OMP, and agents and rules of an Antigravity plugin have no counterpart in it.

A login comes from a [stored secret](../11-credentials-and-sso.md), for example `kleya creds store kiro --variable KIRO_API_KEY` and then `kleya node harness dev --preset kiro -- kiro-cli chat --v3 --no-interactive "…"`. Kiro CLI uses its V2 engine in a run without a terminal unless `--v3`, a saved choice or `--trust-all-tools` says otherwise ([engine, 4 December][kiro-engine]). An organization can also limit Kiro to the servers of its [registry](https://kiro.dev/docs/mcp/registry.md) (30 October), and Kleya cannot see that.

[omp-skills]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/docs/skills.md
[omp-mcp]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/docs/mcp-config.md
[omp-resolve]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/packages/coding-agent/src/config/resolve-config-value.ts
[omp-helpers]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/packages/coding-agent/src/discovery/helpers.ts
[omp-config]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/packages/coding-agent/src/mcp/config.ts
[omp-connection]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/packages/coding-agent/src/capability/mcp.ts
[omp-transforms]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/packages/coding-agent/src/mcp/transforms.ts
[omp-env]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/docs/environment-variables.md
[omp-approval]: https://github.com/can1357/oh-my-pi/blob/v19.8.14/docs/approval-mode.md
[kiro-skills]: https://kiro.dev/docs/skills.md
[kiro-mcp]: https://kiro.dev/docs/mcp/configuration.md
[kiro-powers]: https://kiro.dev/docs/powers/create.md
[kiro-config]: https://kiro.dev/docs/configuration.md
[kiro-install]: https://kiro.dev/docs/getting-started/installation.md
[kiro-auth]: https://kiro.dev/docs/getting-started/authentication.md
[kiro-permissions]: https://kiro.dev/docs/permissions.md
[kiro-engine]: https://kiro.dev/docs/cli/agent-harness.md
[agy-discovery]: https://antigravity.google/docs/customization-discovery.md
[agy-skills]: https://antigravity.google/docs/skills.md
[agy-mcp]: https://antigravity.google/docs/mcp.md
[agy-build]: https://antigravity.google/docs/build-plugins.md
[agy-plugins]: https://antigravity.google/docs/plugins.md
[agy-start]: https://antigravity.google/docs/getting-started.md
[agy-auth]: https://antigravity.google/docs/install.md
[agy-headless]: https://antigravity.google/docs/cli/headless.md

---

## Merge plan

The changes to `08-testing.md` and to the Nodes schema are applied to their pages with the pull request for each harness. The other blocks were applied when `06-library.md` was created, on 2026-12-30. That a Library from the release before gets no credentials until the next `attach` can be tested only when `creds sync` exists.

Of the third pull request, the message for Antigravity CLI and the sessions without a terminal in `docs/library.md` came with the second one. So did `--login` in `library-harness-check` for Kiro. A run of Kiro with a login followed on 2026-12-28. Left is a login for Antigravity CLI, and a run with it. Steps 1 to 5 are done. When the run has been made, correct the tables in `06-library.md` and `docs/library.md` with what it finds, and then take steps 6 and 7.

1. Merge [Attach a Library of skills, MCP servers and plugins to Nodes](merged/2026-12-26-node_library.md) first. It creates `06-library.md`.
2. Apply each block to its page and set the date of the page to the merge date.
3. Fold `HarnessId` into the Nodes schema, without its `$comment`.
4. Remove the open question on HTTP servers with a credential in Antigravity CLI from `06-library.md`, if the first merge moved it there. The new Decision answers it.
5. Move the Open questions below that are still open to `06-library.md`.
6. Set this document to `Merged` with the date, move it to `.specs/changes/merged/` and correct its links.
7. Move its entry in `.specs/README.md` from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- `kleya` and `kleya-noded` have the same revision, as for every request of a Library.
- A Node has `/usr/bin/env`.

**Decisions**

- *One document for three harnesses.* **Yes.** They share the type, the rule on checks and the table of what happens without a terminal.
- *No bridge for Antigravity.* **Kleya ships no program that turns stdio into HTTP.** The Library spec already decided against a Kleya process between a harness and its servers. An operator can declare one as a server of their own, limited to `antigravity`.
- *Read the package of Kiro.* **Its files are a source beside the documentation.** The documentation does not say whether a server gets the environment, and the launcher depends on that. The check with a login has confirmed it.
- *Comments in the `mcp.json` of Kiro.* **An attach does not refuse them.** V3 reads such a file, and the comments are the user's. V2 ignores the file for the user's own servers too. `docs/library.md` says so.

**Open questions**

- Does Antigravity CLI read `GEMINI_HOME`? Its changelog uses the name for the directory, and no page describes a variable. *Recommendation:* find out with the check, and add it to the variables that conflict if so.
- Does an `~/.omp` with only Kleya's files change the first start of OMP? For Kiro it does not. *Recommendation:* look at it in the check before the release.

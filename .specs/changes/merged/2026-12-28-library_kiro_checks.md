# Change: Check with a logged-in Kiro CLI that it understands a Library

**Status:** Merged · **Merged:** 2026-12-28 · **Date:** 2026-12-28 · **Owner:** Kleya maintainers · **Target:** Repo-wide (testing), with the adapter for `kiro` in nodes

`tools/library-harness-check` will run Kiro CLI with the login that `kiro-cli login` left on a machine, on macOS and Linux, and with both of its engines. It will show which statements about Kiro in `docs/library.md` are true. What turns out to be wrong is corrected in the adapter or in the documentation with the same change.

---

## Motivation

Kleya writes skills and MCP servers for Kiro CLI, and nobody has seen Kiro use them. The adapter follows the documentation and the contents of the package. Without a login, Kiro does not even list its servers, so [Serve OMP and Kiro from a Library](../2026-12-27-library_harnesses.md) left six questions open, and `docs/library.md` lists all of Kiro as not checked.

The tool can use only an API key, which Kiro gives to paid plans. It gives each run a `HOME` of its own, where a login with `kiro-cli login` does not count, and it finds leftover processes through `/proc`, which macOS does not have.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`08-testing.md`](../../08-testing.md) | Add a section on the check with real harnesses: its logins, what it may touch, what counts as passed |

`nodes/specs/06-library.md` does not exist yet. Statements about Kiro that the check corrects go into the blocks for that page in [Serve OMP and Kiro from a Library](../2026-12-27-library_harnesses.md), which are not merged. User documentation changes with the result: [`docs/library.md`](../../../docs/library.md) and the [README of the tool](../../../tools/library-harness-check/README.md).

---

## Proposed changes

### `.specs/08-testing.md` → Checks with real harnesses (Add)

A new section before "Snapshot tests":

> ## Checks with real harnesses
>
> [`tools/library-harness-check`](../../../tools/library-harness-check/README.md) attaches a Library to a home directory of its own, starts real harnesses and compares what two recording MCP servers got with what the Library defines. A person runs it after a change to an adapter. CI does not, because it would have to download the harnesses and log in.
>
> Kiro CLI shows nothing without a login. The check can use one in two ways:
>
> | Option | Login | `HOME` | Files of the Library |
> |---|---|---|---|
> | `--login kiro` | The key in `KIRO_API_KEY` | A directory of the run | `$HOME/.kiro` |
> | `--stored-login kiro` | That of `kiro-cli login` on this machine | The real one, because Kiro finds its login there | `KIRO_HOME`, a directory of the run |
>
> With a stored login, these rules hold:
>
> - The check reads, copies and moves no file of the login. Kiro finds it by itself. It may copy sign-ins to MCP servers into `KIRO_HOME`, so the check removes each `KIRO_HOME` at the end.
> - The check writes only below the directory of the run. It compares `~/.kiro/settings`, `~/.kiro/skills`, `~/.kiro/agents` and `~/.agents/skills` before and after by their digests, and a difference is a failure.
> - Kiro keeps its own state beside its login, as in every session. The check removes only the empty directories that V2 makes there for the agents of the check. It switches off updates, telemetry and memory, because Kiro does not see the user's settings.
> - It never passes `--trust-all-tools`. A run approves only the tools of the servers of the check and reading its skills.
> - It says how many questions it will ask a model before it starts. An interrupt ends the run at once, and no further question is asked.
> - It ends only processes that it has started, or that carry the mark of the run in their environment. `HOME` is no such mark here, because every process of the user has the same.
>
> A point is `ok`, `FAIL`, `not seen` or `not checked`. `FAIL` and `not seen` make the run fail. `not checked` does not, but it proves nothing, and says what is missing. A point about something that does not happen is `ok` only if the same session shows that it works. A point about a refusal is `ok` only if the harness tried the call and the server got none.

---

## Implementation notes

### Statements to prove

Each is checked with `--v3` and with `--v2`. "Free" means without a question to a model.

| # | Statement | How | Passed if | Cost |
|---|---|---|---|---|
| 1 | Kiro reads the servers in `mcp.json` | `kiro-cli mcp list` | It names all servers of the Library | Free |
| 2 | It starts stdio servers, also those of a plugin, and calls HTTP servers | A session over [ACP](https://kiro.dev/docs/cli/acp.md) | Each server was started or called | Free |
| 3 | Literal values arrive as written: quotes, `$(…)`, backquotes, `$1`, names of variables, `!…`, an empty value | The same session | The server got exactly the text | Free |
| 4 | A credential from the environment of the session arrives, over stdio and in a header | The same session | As 3 | Free |
| 5 | Without the credential, stdio servers start without the variable, and a header has the text `${KLEYA_MCP_…}` | A session without the variables | As stated | Free |
| 6 | `http://127.0.0.1` works like `http://localhost` | Servers with both | Both were called | Free |
| 7 | An `mcp.json` with comments and a trailing comma is read | The user's file has both before the attach | As 2 | Free |
| 8 | Skills in `~/.kiro/skills` are found | The commands and context of the session, or an answer | Each skill is named, or the answer has the word in its text | Free, or with 10 |
| 9 | Whether `~/.agents/skills` is read | Names of the skills that the user has there, in the same session | V3 names them. V2 is only observed | Free |
| 10 | A model uses a skill once that is approved, and is denied before | `chat --no-interactive`, a question for a word that is only in the text of the skill | Denied, then the word is in the answer | 2 calls |
| 11 | A tool of a server is denied without an approval | `chat --no-interactive`, a request to call it | Kiro tried and denied it, and the server got no call | 1 call |
| 12 | `--trust-tools=@server` allows it | The same with the option | The server got the call | 1 call |
| 13 | `permissions.yaml` allows it with V3, and V2 does not read the file | The same with the file, without the option | V3: the server got the call. V2: denied | 1 call |
| 14 | A running session takes up a changed `mcp.json`, and a new server gets the environment that the session has | Attach a second Library while the session of 2 runs | The new server is started, with the credential that the session has and without another one | Free, or 1 call if only a turn triggers it |
| 15 | What a custom agent gets with and without `"includeMcpJson": true` | Three agents, one session each | As in the results below | Free |
| 16 | The first start with only Kleya's files works | A directory without any setting of the user | As 2 | Free |
| 17 | The settings of the user are the same after a detach | Compare the file | Every byte | Free |

A full run needs 5 calls for each engine, with the cheapest model that calls tools.

### Results

On 2026-12-28 with Kiro CLI 3.14.0 on macOS 27, arm64, with the login of `kiro-cli login`. "Wrong" means that `docs/library.md` said something else before.

| # | V3 | V2 |
|---|---|---|
| 1 | Proven | Proven. The command is the same for both |
| 2, 3, 4 | Proven, also for a value with `${HOME}` in a header. A credential that begins with `()` does not arrive | Proven, also for both of these values |
| 5 | Proven | Proven |
| 6 | Both hosts work. The advice to write `localhost` was wrong | The same |
| 7 | Read, also with a byte order mark | **The whole file is ignored** for a comment, a trailing comma or a byte order mark, and a run says nothing |
| 8 | Proven. Of two skills with one name, the one in `.kiro/skills` is loaded, seen with a workspace | Proven |
| 9 | Read | Not read |
| 10 | Proven. The approval is a rule with `capability: skill`. The guide did not say that one is needed | Proven. The approval is `toolsSettings.read.allowedPaths` of an agent, where `~` is the home directory |
| 11 | Proven. The run exits `0` | The same |
| 12 | Proven | Proven, but not with a custom agent: there `allowedTools` in its file is needed |
| 13 | Proven | Not read, as documented |
| 14 | Proven, without a question in between | The same |
| 15 | With `includeMcpJson`, or with `"tools": ["*"]` even if it is `false`. "Only" was wrong | Only with `includeMcpJson`, and `tools` must name the server |
| 15, skills | An agent knows them without `resources`. The guide was wrong, and so is Kiro's page on skills. Its [agent reference](https://kiro.dev/docs/custom-agents/configuration-reference.md) is right | The same, unless `chat.disableInheritingDefaultResources` is set |
| 16 | Proven. The first screen in a terminal is the same as without Kleya's files | Proven for a session over ACP |
| 17 | Proven | Proven |

Two things nobody had asked. `kiro-cli chat --v3` rewrites the JSON file of a custom agent to its own format when it starts, and keeps a copy with the ending `.bak`. The fields that V2 reads stay. And of several tools with one name, V2 offers only one, from a server that differs from run to run. V3 offers all of them.

The adapter needed no change. Its comments and the guide did.

### Isolation

Kiro documents [`KIRO_HOME`](https://kiro.dev/docs/configuration.md) for a separate profile. With it and the real `HOME`, `kiro-cli` keeps its login and takes `settings/`, `skills/` and `agents/` from there. Kiro still reads `~/.agents/skills` of the real home directory. What Kleya writes there cannot be checked in this way, except that Kiro reads the place at all.

`kiro-cli mcp list global` lists only servers of the user's own agents. It answers `No MCP server configurations found.` although `mcp.json` has servers. `kiro-cli mcp list` without a scope names them.

### Code

- `tools/library-harness-check/check.py` — `--stored-login`, the mark for processes, `ps` in place of `/proc` on macOS, the scope of `mcp list`.
- `tools/library-harness-check/kiro.py` — the sessions over ACP and the points that only Kiro has.
- `tools/library-harness-check/test_check.py` — tests of the check with a stand-in for Kiro.
- `tools/library-harness-check/server.py` — answer and record `tools/call`.
- [`crates/node-core/src/library/harness/kiro.rs`](../../../crates/node-core/src/library/harness/kiro.rs) — only if a statement is wrong.

---

## Merge plan

1. Add the section to `08-testing.md` and set its date.
2. Write the results into this document and into [Serve OMP and Kiro from a Library](../2026-12-27-library_harnesses.md): the table of results, the blocks that are wrong, and the open questions that are answered.
3. Correct `docs/library.md` and the README of the tool.
4. Set this document to `Merged` with the date, move it to `.specs/changes/merged/`, correct its links, and move its entry in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- The person who runs the check may use the login of the machine and accepts the cost.

**Decisions**

- *ACP for what needs no model.* **A session over ACP starts the servers and lists the skills before any question is asked.** Most statements then cost nothing and do not depend on the answer of a model.
- *`KIRO_HOME`, not a copy of the login.* **The login stays where Kiro keeps it.** A link or copy of it in another `HOME` would be a second place for a secret, and Kiro documents neither.

**Open questions**

- Does the same hold on Linux, and with an API key? Nobody has run it there with a login. *Recommendation:* run the check on a Node when a key is at hand.
- Does `--trust-tools=@server` work in V3 with a custom agent? It was tried only without one.

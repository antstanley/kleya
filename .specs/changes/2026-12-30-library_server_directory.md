# Change: Start the servers of a Library that get a secret outside the project, on Nodes too

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** nodes, cli, `node-core`, `library-store`, `kleya-noded`, `kleya`

An MCP server of a Library that gets a secret will start in a private directory on a Node, and no longer in the project. It will get a `PATH` and variables without what a project has put there. The operator's own machine does this with [pull request 178](https://github.com/antstanley/kleya/pull/178). Both places will follow one rule and share its code. A server that needs a certain directory names it with `cwd`, as today. Servers without a secret stay as they are.

---

## Motivation

`npx` looks in the working directory before it asks a registry. If a repository has a package of the right name and version in `node_modules`, `npx` runs that one. On a Node, a harness starts the servers of a Library in its own directory, which is mostly a project. So a repository that somebody has only cloned can decide which program gets the secret of a server. A pinned version does not help, because the repository can name the same version.

This also happens where a harness asks for trust in a folder, because the servers of a Library belong to the user and start without that question.

---

## Affected spec pages

The page `06-library.md` and the quoted parts of the others come with pull request 178. The quotes are from its commit `bb43add4`. This change depends on it.

| Canonical page | Nature of change |
|---|---|
| `.specs/nodes/specs/06-library.md` | `cwd`; the launcher; new section "Start of a server with a secret"; Decisions |
| [`04-local-library.md`](../cli/specs/04-local-library.md) | Refers to that section in place of its own text |
| [`01-command-tree.md`](../cli/specs/01-command-tree.md) | `check` and `attach` name servers; `creds sync` refuses one more state of a Node |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | The same refusal |
| [`08-testing.md`](../08-testing.md) | A project that sets traps |

User documentation in the same delivery: [`docs/library.md`](../../docs/library.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md), [`tools/library-harness-check/README.md`](../../tools/library-harness-check/README.md) and [`CHANGELOG.md`](../../CHANGELOG.md).

---

## Proposed changes

### `.specs/nodes/specs/06-library.md` → Manifest (Modify)

In the row `[mcp.<name>]`, current text:

> `cwd` is a directory below the home directory of the Node. Without it, the harness decides

Becomes:

> `cwd` is a directory below the home directory of the Node. Without it, the harness decides, except for a server that [gets a secret](#start-of-a-server-with-a-secret)

### `.specs/nodes/specs/06-library.md` → Supported harnesses, "Launcher" (Modify)

Current text:

> **Launcher.** A stdio server with a credential or a `cwd` is started through `/bin/sh -c <script> sh [<cwd>] <command> <args>…`, in the same form for every harness, except that OMP gets `/usr/bin/env` before it for a server with literals in `env`:
>
> ```sh
> if printenv V >/dev/null; then export NAME="$(printenv V)"; fi; # once for each credential
> cd "$1" && shift && exec "$@"                                   # without cwd: exec "$@"
> ```
>
> The script never contains `$V`, because Grok Build replaces that by the value before the shell sees it. The secret would then appear in the process list and be run as shell text. The comments above are not part of the script. For `codex`, `env_vars` lists each `V`, since Codex passes no other variables on.

Becomes:

> **Launcher.** A stdio server with a credential is started through `kleya-noded`, in the same form for every harness:
>
> ```text
> /opt/kleya/bin/kleya-noded start-server issues
>   --secret ISSUES_TOKEN=KLEYA_MCP_ISSUES__ISSUES_TOKEN --env LOG_LEVEL=warn
>   --directory /var/lib/kleya/nodes/library/start -- npx -y @example/issues-mcp@2.1.0
> ```
>
> `--secret NAME=V` names the variable that the server reads and the one that the harness has, and never a value. The literals of `env` are arguments too, so the entry itself has no variables. `kleya-noded` is named by the absolute path of the program that serves the Node. `start-server` applies the [rule below](#start-of-a-server-with-a-secret) and replaces itself with the server. It connects to nothing and reads no state. stdout belongs to the server. If it cannot start the server, it says why on stderr and exits `2`. `--help` does not list it.
>
> A server with a `cwd` and no credential is started through `/bin/sh -c 'cd "$1" && shift && exec "$@"' sh <cwd> <command> <args>…`. No text of an entry contains `$` before a name, because Grok Build would replace it. For `codex`, `env_vars` lists each `V`, since Codex passes no other variables on.

In the list for OMP, current text:

> *`env`.* None. A server with literals in `env` is started as `/usr/bin/env NAME=value… /bin/sh -c <script> sh …`, with the same launcher.

Becomes:

> *`env`.* None. A server with literals in `env` and no credential is started as `/usr/bin/env NAME=value… /bin/sh -c <script> sh …`.

### `.specs/nodes/specs/06-library.md` → Start of a server with a secret (Add, before "Bundle and digest")

> ## Start of a server with a secret
>
> A program that gets a secret starts by one rule, on a Node and on the operator's own machine. No file of the project may decide which program that is.
>
> 1. **Directory.** `cwd`, if the server has one. A server of a plugin starts in the root of the plugin, or where its `mcp.json` says. That root is a part of the stored contents. Every other server starts in the **private directory**, which is empty when Kleya makes it.
> 2. **`PATH`.** Every entry that is relative or ends in `node_modules/.bin` is left out, both to find the program and in what the program gets. The program is then started by its absolute path.
> 3. **Variables of npm.** `INIT_CWD`, `NODE_OPTIONS`, `NODE_PATH`, `EDITOR` and all that begin with `npm_` are removed if `npm_command` or `npm_lifecycle_event` is set. `npx` or a script of npm has then started the harness, and these variables have the settings of the project. Without this sign they are settings of the operator and stay.
> 4. **Variables of the Library.** Every `KLEYA_MCP_…` is removed. Then the server gets its own secrets under their own names, and the literals of its `env`, which therefore count in every case. `PWD` is its directory.
> 5. **Core dumps** are forbidden before a secret is used.
>
> What this does for the usual starters:
>
> | Command | What it takes from the working directory |
> |---|---|
> | `npx` | A package of the same name and version in `node_modules`, a program in `node_modules/.bin`, both also in the directories above, and the registry and settings in `.npmrc` |
> | `bunx`, `pnpm dlx` | Settings of the project, such as the registry in `bunfig.toml` |
> | `pipx run` | A program in `__pypackages__` |
> | `uvx` | Nothing: it reads only the configuration of the user and the system. The `PATH` still decides which `uvx` runs |
> | A shim of mise | Which version of Node.js or Python runs |
>
> A path in `args` that is relative, as in `docker run -v ./data:/data`, is meant from the directory in which the server starts.
>
> What differs between the two places:
>
> | | Node | Operator's own machine |
> |---|---|---|
> | Started by | `kleya-noded start-server` | [`kleya library start-server`](../cli/specs/04-local-library.md) |
> | Command, arguments and directory | From the entry of the harness. `status` reports an entry that somebody has changed | From the stored contents, checked against what the operator allowed |
> | Secret | From the variable `KLEYA_MCP_…` in the environment of the harness | From the store of secrets, at each start |
> | No value | The server starts without the variable | The server does not start |
> | Private directory | `<state_dir>/library/start/` | `library/start/` in the state of the set |
>
> **The private directory on a Node.** `kleya-noded` creates it with mode `0700` when it stores a Library that needs it, before it writes any entry. It is `/var/lib/kleya/nodes/library/start/` on a launched Node, so it is on the disk of the Node, outside of the home directory, of every project and of every mounted Space. All servers of the Library share it. It is not emptied between two starts, and an update keeps it. A detach removes it with the stored contents. If `kleya-noded` ends before the entries are written, the empty directory can be left over, and the next attach uses it. If somebody has removed it, the servers that need it do not start, `status` reports the stored contents as `missing`, and `attach --force` makes it again. Whoever serves a machine by hand chooses `--state-dir`, and must choose a directory outside of mounted Spaces and projects.
>
> **A server that needs the project.** Most servers ask the harness for the project, through the roots of MCP. One that only looks at its working directory gets a `cwd`, such as `cwd = "work/app"`. The directory has to exist on each Node, or the server does not start. The files there can then decide what gets the secret, so it should be one that the operator trusts. There is no setting for "wherever the harness is".
>
> **What the operator is told.** After a change, `kleya library attach` and `kleya launch --library` name on stderr each server that starts in the private directory, in the words of `use`. `kleya library check` has a note for
>
> - each server that starts there,
> - each server with a secret and a `cwd`: the files in that directory can decide what gets the secret,
> - each server without a secret that starts with `npx`, `bunx`, `pnpm dlx` or `pipx run`, has no `cwd` and belongs to no plugin, if another entry of the Library has a credential. It starts in the project, and on a Node it has the secrets of the Library in its environment.
>
> **What can undo this.** The rule covers which program Kleya starts for a server. It is not a boundary around the secret:
>
> - *On a Node, the harness has every value in its environment.* So have all programs that it starts: a server without a secret, a test or hook of the repository that an agent runs, and any other program of the same user can read them.
> - *A project can bring servers of its own.* A harness that reads such a file can replace the entry of Kleya by one of the same name, or start another server that reads the variables. OpenCode and OMP do so [without a question](../cli/specs/04-local-library.md#files). The others ask first, as far as that is known.
> - *A project can set variables* through a harness, `direnv` or mise, if the operator has allowed it there. A `NODE_OPTIONS` from such a file reaches the server.
> - *A directory that a project adds to the `PATH` under another name*, such as `.venv/bin` by `uv run`, stays in it. `uv run` has already run code of the project by then.
>
> In a repository that is not trusted, start the harness without the secrets: `kleya library creds revoke` wipes them for every program that starts later.

### `.specs/nodes/specs/06-library.md` → Assumptions and open questions, "Decisions" (Add)

> - *One rule for both places.* **The directory, the `PATH` and the variables are decided by the same code.** Two versions would drift apart, and the difference would show only in an attack.
> - *A program, not a longer shell script.* **`kleya-noded` starts these servers.** A script would have to take the `PATH` apart and remove variables by pattern, without ever writing `$` before a name. The rule could then not be shared.
> - *The definition is in the entry.* **`start-server` on a Node does not read the stored contents.** The harness has the secrets already, so a check at this place would keep nobody from them. Without it, a server that a harness starts late is still the one that the harness has read.
> - *`cwd` is the only setting.* **No option to start a server with a secret in the directory of the harness.** It would bring back what this rule ends, for every repository.
> - *Servers without a secret stay in the project.* **`check` names those that a project can replace.** They get no secret of their own, and some of them work on the files there.
> - *The state directory is not checked.* **An attach does not look whether it is in a mounted Space.** The record of the Library and the programs of plugins are there too. Whoever can write to them needs no trap in a project.

### `.specs/cli/specs/04-local-library.md` → Credentials for MCP servers (Modify)

Current text:

> **Its directory.** A server that gets a secret and has no `cwd` starts in the empty private directory of its set, not in that of the harness. In a project, the files of the repository would otherwise decide what gets the secret: `npx` runs a package from `node_modules` there if name and version match, and an `.npmrc` there can name another registry. This also holds in a folder that the operator has not trusted, because a server of the user starts there too. A server learns the project from the harness, through the roots of MCP. stderr names each server to which this applies. A server of a plugin starts in the root of the plugin, as always. That is a part of the stored contents, which are checked.

Becomes:

> **Its directory, `PATH` and variables** follow the [rule for every server with a secret](#start-of-a-server-with-a-secret), which holds on Nodes too. Without a `cwd`, it starts in the private directory of its set and not in that of the harness, also in a folder that the operator has not trusted. stderr names each server to which this applies.

The paragraph "**Its `PATH` and the variables of npm.**" with its list is removed. Its last paragraph stays:

> A registry or `NODE_OPTIONS` that the operator has set in the environment of the shell still counts, except behind `npx`. `~/.npmrc` always counts.

In "What this protects against", current text:

> and what is said above about `npx` holds for it as for every server that an operator enters by hand

Becomes:

> and a project can replace it through `npx`, like every server that an operator enters by hand

### `.specs/cli/specs/01-command-tree.md` → Library (Modify)

Current text:

> It asks the Node for the digest of its Library before the first question, and refuses if that is another one.

Becomes:

> It asks the Node for the state of its Library before the first question. It refuses if the digest is another one, or if the `kleya-noded` there would write the entries differently (`stale`).

In the table of exit codes, current text:

> `creds sync`: the Node has none or another version of the Library, a name has no source

Becomes:

> `creds sync`: the Node has none or another version of the Library, or entries of an earlier `kleya-noded`, a name has no source

### `.specs/11-credentials-and-sso.md` → Credentials for the servers of a Library (Add, after "One version of the Library")

> - **Entries as this release writes them.** If the Node has the right Library, but an earlier `kleya-noded` wrote the entries, nothing is sent (`2`), and the message names the `kleya library attach` that renews them. An old entry can start a server in the project.

### `.specs/08-testing.md` → the list on Libraries (Add, after the point on the credentials of a Library)

> - Attach a Library to a loopback Node, deliver a secret, and start its servers from the entries of each harness, in a project that sets traps. Verify that no trap runs, and which directory, `PATH` and variables each server gets: with and without `cwd`, from a plugin, and in a harness that `npx` has started. Verify that a server without a secret still starts in the project.
> - Verify the private directory: its mode, after an attach that ends at each step, after an update and after a detach, and that a server without it does not start and `status` says so. A Node with entries of an earlier form is `outdated`, `creds sync` sends it nothing and exits `2`, and an attach without `--force` renews the entries.

---

## Type changes

None. `library.toml`, the index, the digest and `LibraryReport` stay as they are, so approvals and attached Libraries stay valid. `LibraryReport.stale` exists.

---

## Which Libraries change

| Server with a `command` | On a Node after the next attach |
|---|---|
| With a credential, no `cwd`, not from a plugin | Starts in the private directory. It no longer finds files of the project by a relative path |
| With a credential and a `cwd`, or from a plugin | The same directory as before. `PATH` and variables are cleaned |
| Without a credential | As before |

A server with a `url` is not affected. On the operator's own machine, nothing changes after pull request 178.

No Library has to be edited to stay valid. The operator learns of the change from the changelog, from `check`, and from `status`: a Node with the new `kleya-noded` and old entries is `outdated`. An update of a Node ends all delivered secrets, because they are only in memory. The next `creds sync` then refuses until the Library is attached again. So no server gets a new secret by the old rule. A harness that runs has to be started again.

---

## Implementation notes

### What was looked at

- [`launcher.rs`](../../crates/node-core/src/library/harness/launcher.rs) renders the entries. `program_of` and `plain` there already give both places the same command, arguments and directory. `launch` builds the shell script. Its part for secrets goes, because a Node was its only user.
- On the branch of pull request 178, `crates/kleya-cli/src/library/start.rs` has `Inherited`, `without_projects` and `find`. They are the rule for the `PATH` and the variables. `crates/library-store/src/contents.rs` has `start_directory`, and `library/start` is kept by `clean` and goes with a detach.
- The condition for the directory in `install` and `compare` of `library-store` asks for permissions, which only a set on the operator's own machine has. On a Node, it has to ask whether the Library has a server that starts there. The directory counts as missing only if the recorded entries are those that this `kleya-noded` writes. Otherwise a Node with old entries would be `drifted` in place of `outdated`, and would need `--force`.
- A Node gives the variables to a program in `secrets` of [`session/library.rs`](../../crates/node-daemon/src/session/library.rs). That stays. `kleya-spaced` starts no server of a Library and gives it no secret, so nothing changes there. A harness that runs in a mounted Space on a Node is covered, because its servers start outside the mount.
- The source of npm 11.21.3 with its `libnpmexec` was read, and nothing was run: `npx` looks for `node_modules/.bin/<argument>` from the project up to `/`, and then for a package of that name and version in the tree of the project. The rows for `bunx`, `pipx` and `uvx` follow their documentation. For `pnpm dlx`, the row is an assumption.

### Where the code goes

- `node-core::library::start` (new, pure): `Inherited` and `without_projects`. `kleya` and `kleya-noded` use them.
- `library-store::start` (new): finds the program and returns a `Command` that is ready. The caller replaces itself with it. `library-store` still [starts no program](../architecture-principles.md#dependency-graph). It is here and not in `node-core`, because it looks at files. `is_program` in `commands.rs` and its copy in `kleya-cli` become one.
- `render` gets the path of `kleya-noded` beside `NodePaths`, and checks it like that of `kleya` in `Receivers::start`. `kleya-noded` takes it from `current_exe` when `serve` begins, before an update can replace the file.
- `start-server` is handled in `main.rs` of `kleya-noded` before descriptors are closed and the log is started, like `enter`.

### Pull requests

Both come after pull request 178.

1. **One implementation.** The code moves, and `kleya library start-server` uses it. No behaviour changes, and the tests of 178 stay as they are.
2. **Nodes.** The launcher, the private directory, the refusal of `creds sync`, the notes of `check`, the documentation, and the check with real harnesses.

### Tests

The tests of the second pull request start the servers through a real `kleya-noded` and the entries in the files of the harnesses, so they run on the code before the change too. They are the first commit of that pull request, which quotes how each trap runs there.

The last column is what the code says. Nobody has run it yet.

| Way of starting | Trap in the project | Before the change |
|---|---|---|
| `npx`, as a stand-in that looks up `node_modules` like npm | Package of the same name and version | Runs |
| The same | `node_modules/.bin/<package>@<version>`, also in a directory above | Runs |
| The same, harness started by `npx` | `.npmrc` with a registry and `node-options` | Both reach the server |
| `pipx run`, as a stand-in | `__pypackages__` | Runs |
| A command by its name, harness started by `npx` | Program of that name in `node_modules/.bin`, which is first in the `PATH` | Runs |
| A command by its name, `.` in the `PATH` | Program of that name in the project | Runs |
| A server of a plugin, `./bin/…` and by its name | Both programs in the project | Only the second runs, through the `PATH` |
| `cwd` | Each of the above | Only through the `PATH` |
| `uvx`, as a stand-in | A `uvx` in `node_modules/.bin` | Runs |

- Each server without a trap: values with quotes, `$(…)`, backquotes and spaces arrive unchanged, also as literals. A literal `NODE_OPTIONS` or `npm_config_registry` of the Library arrives also behind `npx`. The server has no variable of another server. Without a value it starts without the variable.
- Snapshots of all seven adapters. No text has a `$` before a name. OMP and Kiro resolve nothing in the new entries.
- `kleya-noded` replaced by a rename while a harness runs: the next server starts.
- `check`: each note once, and none for a Library without credentials.

**With real harnesses**, by hand on a throwaway Linux host, with [`tools/library-harness-check`](../../tools/library-harness-check/README.md):

- `check.py --attach` again for every harness, because every entry with a secret changes. `attach_library` gets the path of a built `kleya-noded`. The points for hostile values and for a plugin must stay `ok`.
- A new point, `project is ignored`: the harness starts in a project with the traps and with the variables of `npx`. One server starts with the real `npx`. The right package is installed globally in the home directory of the check and the trap has the same name and version, so no registry is needed. The point is run once with the code before the change, and must then fail.
- Kiro and Antigravity start no server without a login. The point is `not checked` for them, or is run where a person has logged in.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge. The links to "Start of a server with a secret" then lead to `nodes/specs/06-library.md`, and those inside of it are adjusted to its place. Add the results of the check to the section "Check with real harnesses" there.
2. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

What this means for other changes:

- **[Use a Library on the operator's own machine](https://github.com/antstanley/kleya/pull/178)** (`library_use`) must be merged first. Its rule stays, and its text moves to the page for Nodes.
- **[Attach a Library to Nodes](https://github.com/antstanley/kleya/pull/178)** (`node_library`) is merged into the pages by the same pull request. This change replaces its launcher for servers with a secret.
- **[Serve OMP and Kiro from a Library](2026-12-27-library_harnesses.md)** (`library_harnesses`) describes the form with `/usr/bin/env` for OMP. It stays only for servers without a secret. If that document is merged later, its blocks on the launcher are left out.
- **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** (`node_agents`) is not affected. `--preset` gives secrets to a program that the operator names, in the directory that they choose.
- **[Harnesses, tools and logins of Nodes](https://github.com/antstanley/kleya/pull/175)** changes neither the entries nor the start of a server. mise picks versions by the working directory. A server in the private directory gets the version of the user.
- **[Update all of Kleya on a Node](https://github.com/antstanley/kleya/pull/176)** renames a new `kleya-noded` over the old one, so the path in the entries stays right. After the update that brings this change, the Library has to be attached again. `status` and `creds sync` say so.
- **[Give daemons only the variables that they need](https://github.com/antstanley/kleya/pull/173)** has a stricter rule for the `PATH` of daemons. See the second open question.

---

## Assumptions and open questions

**Assumptions**

- A harness passes `KLEYA_MCP_…` on to the program of an entry, as the check with real harnesses has shown for `/bin/sh`.
- The harness runs as the user of `kleya-noded`, and can start that program.
- Kleya is before its first release, so entries of the earlier form need no support.

**Decisions**

- *Refuse secrets for old entries.* **`creds sync` exits `2`, and does not only warn.** An approval lets it run without a person, and a warning would then reach nobody.
- *Values stay in the environment of the harness.* **`start-server` does not fetch them from `kleya-noded`.** That would take them from the harness for stdio servers, as on the operator's own machine. But headers need them there, and any program of the user could ask `kleya-noded` too.
- *No separate note in the question of `creds sync`.* **It already names a `cwd`.** The private directory is the safe case.

**Open questions**

- *Servers without a secret on a Node.* They start in the project, and have all secrets of the Library in their environment. A repository that replaces one through `npx` can read them. Should they start in the private directory too, if the Library has a credential? *Recommendation:* no. Some of them work on the project, and a test of the repository that an agent runs can read the same values. `check` names them, and a `cwd` outside of projects closes the gap for one server.
- *The stricter rule for the `PATH`.* Pull request 173 leaves out every directory in a project, by marks such as `.git` and `package.json`. Should servers with a secret follow it? *Recommendation:* yes, for both places at once, in a small pull request of its own when 173 and this change are merged. It would also cover `.venv/bin`.
- *A server that needs a secret and the project of the moment.* Is there one that neither asks for the roots of MCP nor takes the directory as an argument? *Recommendation:* add no setting until somebody has such a server.

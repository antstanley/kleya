# Library Guide

A **Library** is one definition of the skills, MCP servers and plugins that your coding agents should have. Without it, you repeat the same setup for each agent on every machine, because each one has its own place and format for MCP servers.

It works for Claude Code, Codex, OpenCode, Grok Build, Antigravity CLI, Kiro CLI and OMP. This page calls these programs **harnesses**: a harness is the program in which an agent runs. Not everything is checked with every harness: see [what is not checked](#what-is-not-checked-yet).

You write a Library once and check it with `kleya library check`. Then you [use it on your own machine](#use-it-on-this-machine) with `kleya library use`, also for [one project only](#use-it-in-one-project), and put it on your Nodes with `kleya library attach` or while you [launch](#attach-it-at-launch) them. For your own machine you need nothing but `kleya`: no Node, no cloud account and no login.

## Quick start

Create `~/.config/kleya/libraries/team/library.toml`:

```toml
version = 1
name = "team"

[skills.review]
path = "skills/review"

[mcp.issues]
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
```

Put a skill at `skills/review/SKILL.md` beside it:

```markdown
---
name: review
description: Reviews a change before it is merged.
---

Read the diff and look for missing tests.
```

Then check it,

```bash
kleya library check team
```

and give it to the coding agents on this machine:

```bash
kleya library use team --dry-run   # what would change
kleya library use team
kleya library use --none           # everything as it was before
```

The argument is a name, which means `~/.config/kleya/libraries/<name>/` and must be the `name` in its manifest, or a path. A path contains a `/`, so write `./team` for a directory that is here.

`check` contacts no other host and changes nothing. It prints:

- the **digest**, which covers every file and server. Two Libraries with the same digest are the same;
- each skill, and each server with its command or URL, its header names and its credentials;
- where each harness would get them;
- **notes** about what is accepted but deserves a look, such as a skill that runs a command when it is loaded.

Read the commands and the notes before you use a Library that someone else wrote. An MCP server runs with all rights of your user. `check` applies the rules below, but it cannot tell whether a program is harmless.

## Use it on this machine

```bash
kleya library use team                    # for every harness in the Library
kleya library use team --harness codex    # only for Codex. Repeat --harness for more
kleya library status --here               # what is in use, and whether it is still as written
kleya library use --none                  # take it away again
```

One Library is in use at a time. Using another one replaces it, and what you leave out with `--harness` goes too. Kleya also sets up harnesses that you have not installed yet, which creates directories such as `~/.grok`. Name yours with `--harness` if you do not want that.

After a change, stderr says for each harness what a session that runs already needs, for example a restart.

- **Your files come back.** `use` keeps a copy of each configuration file that it changes, and `use --none` puts it back byte for byte. If you or a harness changed the file in between, Kleya removes only its own entries and keeps the rest, so the layout can differ a little. stderr then names the file.
- **Nothing of yours is replaced.** If you have a skill or server of the same name, `use` changes nothing and exits `2`. [Troubleshooting](troubleshooting.md#kleya-library-use-is-refused-exit-2) explains each reason.
- **End your harnesses before `use --none`.** One that still runs can write its old settings back, with entries of the Library in them.
- **A server can get a secret** that you have stored with `kleya creds store`. `use` asks you first. A server that cannot get its credential is left out, everything else is installed, and the exit code is `1`. See [Credentials on this machine](#credentials-on-this-machine).
- **`default_library` has no effect here.** It is for `kleya launch`.

**Your settings are in a repository?** If `~/.codex` or `~/.claude` is a link, for example into a repository with your dotfiles, `use` refuses it and shows where it leads. Add `--follow-links` once to allow it. The files of the Library then appear in that repository, so take care not to commit them. stderr also names the repository if a directory such as `~/.claude` is one itself.

**You moved a directory?** `use` follows `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME` and `XDG_CONFIG_HOME` if they are set, and says so. They must be absolute paths. If one changes later, `status` shows `drifted` with both directories, and the next `use` moves the files. Kleya cannot follow the variables of OMP, such as `PI_CODING_AGENT_DIR`: unset them, or leave OMP out with `--harness`.

Kleya keeps its records and the copies in `~/.config/kleya/in-use/`. The copies can hold secrets that you wrote into your settings, so only you can read them, and Git ignores the directory. `use --none` deletes it. Do not change or delete it yourself: without it, Kleya no longer knows which entries are its own. If it is damaged, see [Troubleshooting](troubleshooting.md#the-record-of-kleya-library-use-cannot-be-read-exit-74).

## Use it in one project

```bash
cd ~/src/shop
kleya library use data --project          # only for this project
kleya library status                      # this machine, this project and your Nodes
kleya library status --here               # this machine and all of its projects
kleya library use --none --project        # take it away again
```

Harnesses that you start in this project get the Library `data` in addition to the one that you use for the whole machine. Each project can have a Library of its own, up to 256 projects. A Git worktree and a workspace of `jj` count as projects of their own.

The project is the nearest directory with `.git` or `.jj` at or above the current one, or else the current directory. `--project=DIR` names another one. Write the `=`.

**Nothing of it gets into a commit.** The files are for you and this machine only:

- Kleya adds new files and never changes one of yours, not even with `--force`. If `.codex/config.toml` is there already, `use` changes nothing and exits `2`.
- A `.gitignore` beside the files hides them, and itself, from Git and `jj`. Your own `.gitignore` files stay as they are.
- `use` asks `git`, and `jj` if you use it, whether a commit ever had a file in one of these places. If so, it refuses. This can take up to a minute in a large repository, and contacts no other host.

Some things you should know:

- **Harnesses ask whether you trust the folder.** Kleya never answers for you. After `use`, stderr says which harness asks, and which one you have to start in the root of the project.

  | Harness | Asks before it starts the servers | Started in a subdirectory |
  |---|---|---|
  | Claude Code | Yes, for the folder and each server | Finds the skills, not the servers |
  | Codex | Yes, for the folder | Finds both if the root has `.git` |
  | OpenCode | No | Finds both |
  | Grok Build | Not known | Finds both if the root has `.git` |
  | Antigravity CLI | Yes, at its start | Finds both |
  | Kiro CLI | Yes, for the folder | Not known |
  | OMP | No | Finds the skills, not the servers |

- **The same name twice.** If a server of the project has the name of one of your own, that of the project counts. Claude Code starts both. For Antigravity CLI, nobody has tried it. If you have a skill of the same name with other contents, Claude Code would use yours, so `use` refuses it as `hidden`.
- **OMP reads the files of Codex and OpenCode in a project,** and starts their servers too. stderr names them. A value that begins with `!` is refused there, because OMP would run it as a command.
- **A commit that you fetch later can have a file in the same place.** `status` then shows it as `conflict`, with `is or was in the repository of the project`. Run `kleya library use --none --project`. Git has put the file of the commit there already, and Kleya leaves it alone. With `jj`, also run `jj restore <file>`. If the commit has a `.gitignore` in such a place, `git status` shows files of Kleya, so do this before you run `git add --all`.
- **`git add --force` and `docker build` do not care about a `.gitignore`.** The files hold no secret, but they name programs on your machine.
- **`git clean -x` deletes the files.** `kleya library use data --project --force` puts them back.
- **You moved the project?** Kleya finds the Library again. If you deleted it, `kleya library status --here` still lists it, and `kleya library use --none --project=<old path>` forgets it. A copy of a project has the files, but no Library in use: delete them there.
- **Not in a Space.** A project in a mounted Space, or in a local copy of one, is refused, because the files would reach hosts that do not have what they refer to. [Start your agent with the Library](#use-it-for-one-session) instead. Your home directory is no project either.
- **Links are not followed.** If `.codex` in the project is a symlink, `use` refuses it.
- **Submodules get no files.** If `.agents` or another directory of a harness is a submodule or a repository of its own, `use` refuses it. Name the other harnesses with `--harness`.

## Use it for one session

```bash
kleya library run data -- claude
kleya library run data -- opencode run "review the last commit"
kleya library run data --without-skills -- codex
```

This starts the harness in the current directory with the Library, and only this session has it. Kleya writes no file into the project or into your settings, so it also works in a Space, and where `use --project` is refused. What you already use on this machine or in the project is there too.

Everything after `--` is the program and its arguments. The exit code is that of the program.

| Program | Servers | Skills |
|---|---|---|
| `claude` | Yes | Yes, as `kleya-library-run:<name>` |
| `opencode`, version 1 | Yes | Yes |
| `codex` | Yes | No, so a Library with skills needs `--without-skills` |

OpenCode 2, Grok Build, Antigravity CLI, Kiro CLI and OMP are refused, because they cannot take a Library for one session only, or nobody has checked it yet.

- **Servers can get credentials,** also in a header and from `github` and the like. `run` asks each time. See [Credentials on this machine](#credentials-on-this-machine).
- **The same server name twice.** Codex and OpenCode would mix a server of yours with the one of the Library, for example its variables. If that could happen, `run` refuses to start and names the file. Rename one of the two. This also covers the file in `OPENCODE_CONFIG`, the settings in `OPENCODE_CONFIG_CONTENT`, and a profile that you give Codex with `-p`.
- **Codex gets the servers as arguments.** Other users of this machine can see them in the list of processes. They hold no secret.
- **Ctrl-Z, `fg` and `nohup`** work as without `kleya`. On macOS, `nohup` does not protect the harness: use `tmux` there.
- **The files for the session** are in `~/.config/kleya/in-use/run/`. They go when the harness and all that it started have ended.

## Put it on Nodes

```bash
kleya library attach team --node dev --node ci --dry-run   # what would change
kleya library attach team --node dev --node ci
kleya library status                                       # this machine, this project and every Node
kleya library detach --node dev
```

A Node has at most one Library. Attaching another one replaces it, and attaching the same one again does nothing. The skills and servers are installed for your user on the Node, and also for harnesses that you install later. Restart a harness that is running, because most read a changed Library only when they start.

`attach` prints one row for the Node and one for each item:

```text
dev	changed	team	4f1c…
dev	create	.agents/skills/review
dev	create	.codex/config.toml#mcp_servers.issues
dev	missing-command	issues
```

`missing-command` means that the Library is attached, but the program of this server is not on the Node. `attach` installs no programs. New AWS Nodes have `npx` from their first boot. If yours has none, [install Node.js](troubleshooting.md#program--not-found-in--exit-74). `missing-credential` names a value that a server lacks. The server starts without it until you [send it](#send-credentials-to-a-node), and stderr shows the command.

### Attach it at launch

```bash
kleya launch --name dev --library team
```

`kleya` checks the Library before it starts anything. If it is not valid, or does not go together with the settings of `--machine`, the launch exits `2` and costs nothing. `--dry-run` checks it too. The Node gets the Library as it was at that moment, after the machine settings and before `--remote-job` and `--connect`.

To use one for every launch, name it in `~/.config/kleya/config.toml`:

```toml
default_library = "team"
```

Each launch then says that it uses this Library and why. If the Library is missing or not valid, the launch exits `2`, and the error names the file with the setting. `--library` replaces it, and `--no-library` leaves it out. Nodes that you have already are not changed.

- **A program or credential is missing.** That is a warning, and the launch goes on.
- **The Node does not take the Library.** The launch stops before the job and the shell. The Node keeps running, and stderr names the commands that do the rest. Do not launch again.
- **The launch fails or is interrupted earlier.** stderr names the commands for the Library and for every other step that is not done, in their order.
- **`--no-wait-bootstrap` and `--enrollment fingerprint`** end before the Node can take a Library, so stderr names the command for later. They do not check `default_library`. `--library` cannot be combined with `--no-wait-bootstrap`.

### What happens to your own settings

Harnesses keep MCP servers in the same file as your settings, for example `~/.codex/config.toml`. Kleya adds and removes only its own entries. Your values, comments and layout stay. Only a comment that you write inside an entry of Kleya goes when that entry goes. It records what it wrote and never overwrites anything else:

- If a skill or server of the same name is already there, `attach` changes nothing on this Node and exits `2`. Rename or remove yours, or rename it in the Library. `--force` does not help here.
- If you change something that Kleya wrote, `status` shows the Node as `drifted`. `attach` and `detach` then refuse until you add `--force`, which gives up your change.
- What a harness adds to an entry, such as an approval of a tool, is kept by an update and is no drift. It goes with the entry.
- On a Node, Kleya follows no symlinks. If `~/.codex` or `~/.agents` is a link, for example into a repository with your dotfiles, `attach` refuses it.

If the Node stops in the middle of a change, the next request to it completes the change or undoes it.

### `status`

| State | Meaning |
|---|---|
| `current` | The Library is there, and every item is as written |
| `outdated` | Another version or another Library is there, or a newer release of Kleya would write it differently. Run `use` or `attach` |
| `drifted` | Something was changed, moved or removed |
| `unknown` | The Library to compare with is not on this machine, or is not valid |
| `none` | No Library is in use or attached |
| `unreachable` | The Node did not answer within 10 seconds, or gave no usable answer. For this machine: another command was changing the Library, or a file could not be read. For a project: it is gone |

`status` shows this machine first, then the project of the current directory if it has a Library, and then every paired Node. `--here` leaves the Nodes out and shows all projects, and `--node` shows only the Nodes that you name.

It compares this machine and each project with the directory from which you used the Library, and a Node with the Library in `~/.config/kleya/libraries/` that has the name the Node reports. Name one, as in `kleya library status ./team`, to compare with that.

## `library.toml`

| Entry | Meaning |
|---|---|
| `version` | `1` |
| `name` | Lower-case letters, digits and `-`, a letter first, at most 32. Not `kleya-library` |
| `harnesses` | Harnesses that get the Library. Default: all of `claude-code`, `codex`, `opencode`, `grok`, `antigravity`, `kiro` and `omp` |
| `[skills.<label>]` | `path` to a skill, or to a directory whose children are all skills |
| `[mcp.<name>]` | One MCP server, see below |
| `[plugins.<label>]` | `path` to a plugin, see below |

Unknown fields and duplicate keys are errors.

A new release of Kleya can support more harnesses, and a Library without `harnesses` then gets them too. It has another digest from then on, so `status` shows `outdated` until the next `attach`. An older `kleya` on another machine still computes the old digest: it also shows `outdated`, and an `attach` from there takes the new harnesses out again. If you share Nodes with others, update together, or write `harnesses`.

### MCP servers

A server is either a program that the harness starts, or a URL (Streamable HTTP):

```toml
[mcp.issues]
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
env = { LOG_LEVEL = "warn", ISSUES_TOKEN = { credential = "github" } }
cwd = "work"

[mcp.docs]
url = "https://mcp.example.com/docs"
headers = { X-Tenant = "public" }
bearer = { credential = "docs" }
harnesses = ["claude-code", "codex", "opencode", "grok", "kiro", "omp"]
```

| Field | Rule |
|---|---|
| `command` | A name on the `PATH`, or an absolute path |
| `cwd` | A directory below the home directory of the Node |
| `url` | `https://`, or `http://` for a loopback host. No user name, password or fragment |
| `harnesses` | Limits the server to some of the harnesses of the Library |
| `floating` | `true` accepts a program without an exact version |

**Pinned programs.** `npx`, `bunx`, `pnpm dlx`, `uvx` and `pipx run` need an exact version (`name@1.2.3`, or `name==1.2.3` for Python), and `docker run` and `podman run` an image digest. Otherwise two Nodes with the same Library could run different programs. If you accept that, set `floating = true`. An exact version does not pin the dependencies of the package.

**Text is literal.** Harnesses replace different placeholders, so `{{`, `{env:`, `{file:` and a `$` before a name are refused in `command`, `args`, `env`, `cwd`, `url` and `headers`.

### Credentials

Never write a secret into a Library. Write `{ credential = "NAME" }` instead, where `NAME` is one of these:

| Name | Meaning |
|---|---|
| `github`, `gcp`, `cloudflare` | The value of this [session preset](credentials.md) |
| `aws`, `azure` | One value of this session preset. It needs a `variable`, such as `{ credential = "aws", variable = "AWS_SESSION_TOKEN" }` |
| Any other name, such as `docs` | A secret that you store on your own machine under this name. Lower-case letters, digits and `-`, a letter first, at most 32 |

`variable` is an error for every name except `aws` and `azure`, because the others stand for one value. The presets `agent` and `git` are refused. `check` accepts the names, and does not look whether a [secret](credentials.md#stored-secrets) exists.

A literal value is refused if the name of the variable, header or query parameter ends with `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `PRIVATE_KEY`, and for `Authorization`, `Proxy-Authorization` and `Cookie`. `args` are not checked. They show in the list of processes, so keep secrets out of them.

#### Credentials on this machine

```bash
kleya creds store docs --variable DOCS_TOKEN    # once
kleya library use team
```

If a server of the Library names a stored secret, `use` shows which program would get it, and asks before it changes anything:

```text
These programs on this machine can read and keep these secrets whenever a harness starts them, and each works until its issuer ends it:
  docs  9c04e7a15d2b8f36  for docs (npx -y @example/docs-mcp@2.1.0)
Allow this for user library 'team' until it is changed or removed? [y/N]
```

- **No file has the secret.** The harness starts `kleya` in place of the server. `kleya` reads the secret and starts the server with it. The harness and its other servers do not get it.
- **You need a terminal.** Without one, or with any answer but yes, nothing is changed and the exit code is `10`.
- **You are asked once for each server.** Kleya asks again if the command, the arguments, the variables, the directory or, for a plugin, a file of it changes. A new value with `kleya creds store` needs no question, only a restart of the harness. To take a secret back, run `kleya creds remove docs`, or `kleya library use --none`. A server that runs keeps what it has.
- **The server starts in an empty directory,** unless it has a `cwd` or belongs to a plugin. Otherwise a repository that you have only cloned could put its own program in the place of the server and get the secret. A server that wants to know your project has to ask the harness for it, which MCP calls *roots*. stderr names each server that this applies to.
- **Registries of a project do not count.** If you start your harness with `npx`, the server does not get the settings of npm from there, and also no `NODE_OPTIONS`, `NODE_PATH` or `EDITOR`. Your own `~/.npmrc` still counts.

`use` can give only stored secrets, and only to servers with a `command`. It leaves the others out and names the reason. For these, `kleya library run` is the way:

| The server needs | `kleya library use` | `kleya library run` with `claude` or `opencode` 1 | `kleya library run` with `codex` |
|---|---|---|---|
| A stored secret in `env` | Yes | Yes | Yes |
| `github`, `aws` and other credentials that end by themselves, in `env` | Left out | Yes | Left out |
| Any credential in a header or `bearer` | Left out | Yes | Left out |

`run` asks each time, because its permission ends with the harness and the programs that it has started. In the last two rows, the harness itself holds the value while it runs, and its other servers and tools can read it. Without a terminal, or if you say no, nothing is started and the exit code is `10`.

After an update of `kleya` on a Mac, macOS may have to ask you again. Until then, the servers do not start. Run `kleya library status --here` in a terminal window and allow it there.

This protects your secret from files, logs, other servers and changes in the Library. It does not protect it from programs that run as you: they can start the server or read the store of your secrets.

#### Send credentials to a Node

```bash
kleya creds store docs --variable DOCS_TOKEN    # once, on your own machine
kleya library attach team --node dev
kleya library creds sync team --node dev
kleya node harness dev --pty -- claude
```

`creds sync` shows which server gets what, and asks before it sends anything:

```text
servers of the Library 'team' on node 'dev' (i-0123456789abcdef0) that need credentials:
  docs (https://mcp.example.com/docs) gets docs as Authorization
Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
  docs  9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
Send them to node 'dev' (i-0123456789abcdef0) for these servers, until 2026-12-27 18:30 UTC? [y/N]
```

- **You have to be at a terminal**, or have [approved the servers in advance](#approve-servers-in-advance). Otherwise nothing is sent and the exit code is `10`.
- **Who gets the values:** what you start with `kleya node harness`, `kleya node terminal` or `kleya connect`. `kleya node exec` and jobs do not. Each value has a variable of its own, such as `KLEYA_MCP_DOCS__AUTHORIZATION`, so no other program takes it for its own login.
- **For how long:** 24 hours, or 1 to 168 with `--ttl-hours`. If a credential such as `github` ends earlier, all of them go then. If a Library needs no stored secret, only credentials such as `github`, they stay until the first of them ends, unless you set `--ttl-hours`. `kleya library status` shows the time in the row `credentials-until`, and [`kleya status`](nodes.md#see-how-all-nodes-are) names it as a problem from two hours before the end until you send new ones or take them back. The Node keeps them only in memory, so they are also gone after its daemon or the Node restarts.
- **After another version of the Library is attached,** or after `detach`, they are gone too. Send them again. A server whose URL or command has changed never gets a secret that you allowed for the old one.
- **What runs already does not change.** Start a harness again after `creds sync`. If a terminal multiplexer such as `tmux` runs, end it too. The background service of OpenCode 2 ends with `opencode service stop`, and for OMP see [below](#omp).
- **To take them back:** `kleya library creds revoke --node dev`. Do this before `kleya node revoke`, which does not wipe them. Programs that run keep what they got. To be sure, end the secret where you got it.

### Approve servers in advance

If a script or an agent is to launch Nodes while you are away, allow it for some hours:

```text
$ kleya creds approve docs --library team --hours 12
Programs on these Nodes can read and keep these secrets, and each works until its issuer ends it, also after this approval has ended:
  docs  9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
Send them without asking to every Node that this machine has launched or launches, for these servers as they are now, for 12 hours, until 2026-12-27 06:30 UTC? [y/N] (60 s, then no) y
approved docs until 2026-12-27 06:30 UTC for the server docs
```

Until then, this needs nobody at the terminal:

```bash
kleya launch --name dev-2 --library team
kleya library creds sync team --node dev-2
```

- **Only for these servers as they are now.** If the URL, the command, an argument, a variable, a header, the directory, a credential or the harnesses of a server change, or any file of its plugin, `creds sync` asks again. So it does if another server gets the same secret. Without a terminal it sends nothing, exits `10`, and names the server and the command to approve again.
- **More than the URL or command counts.** If a server also has variables, headers, a directory or files of a plugin, the question names them. Any of them can send your key elsewhere, so look at them with `kleya library check team` and in the Library before you say yes.
- **The rest of the Library can change.** Other skills, or fewer servers, do not matter.
- **Not if somebody has changed files on the Node.** If `kleya library status --node dev-2` shows `modified` or `missing`, a server there can be another one than in your Library. Then `creds sync` asks again, or exits `10` without a terminal.
- **Not for programs.** A secret has one approval: with `--library` for servers, without it for `--preset` and Spaces. A new one replaces the old one. If you need both, or two Libraries, store the secret under two names.
- **Only stored secrets.** If the Library also needs `github` or another credential that is issued anew, somebody has to be at the terminal.
- [The other rules](credentials.md#approving-secrets-in-advance) are the same: only Nodes that this machine launched, only this value, and copies of up to 24 hours.

An approval keeps a changed entry from sending your key elsewhere. It does not protect you from the author of a skill or server that you install: these run as your user on the Node and can read the keys of all servers there. It also does not notice a change in a program that a package registry delivers or that is on the Node already.

### What to know about the values

**Every program of your user on the Node can read these values**, also a skill or another MCP server. Use a token that can do only what the server needs.

A value for a header cannot have a `"`, `\`, `$` or `{`, because some harnesses would read them as more than text. For `env`, they are allowed.

**A running process keeps an old value.** After a credential changes, end every session of the harness. OMP also keeps servers running in the background, see [OMP](#omp).

Antigravity CLI reads only literal headers. For a server that needs a credential in a header, leave it out with `harnesses`, or give it a server with a `command`, which gets the credential in `env`.

### Skills

Skills follow the [Agent Skills](https://agentskills.io/specification) format. Two things are refused, because Claude Code would run code from them without a question: files and directories whose name begins with `.`, and the frontmatter field `hooks`. The `name` in `SKILL.md` decides where a skill is installed, and no two skills may share it.

### Plugins

A plugin is a package in the vendor-neutral [Agent Plugins](https://agent-plugins.org/specification) 1.x format, with a `plugin.json` at its root. Kleya takes its skills and MCP servers, which every supported harness can use.

```toml
[plugins.deploy]
path = "plugins/deploy"
omit = ["hooks"]

[plugins.deploy.mcp.deployment-api]
bearer = { credential = "deploy" }
harnesses = ["claude-code", "codex", "opencode", "grok", "kiro", "omp"]
```

What some harness does not support is refused until you leave it out with `omit`:

| `omit` entry | Leaves out |
|---|---|
| `hooks` | `hooks.json` |
| `extensions` | Parts for a single client: fields `extensions`, and root directories with a `.` in their name. A directory that only has a `marketplace.json`, such as `.agents/plugins/marketplace.json`, needs no `omit`: it lists plugins for a marketplace, and Kleya leaves it out by itself. If an entry in it adds a part to a plugin, such as `hooks`, it still needs `omit` |
| `mcp.<server>` | One server, for example one with the transport `sse` |

A table `[plugins.<label>.mcp.<server>]` adds credentials (`env`, `headers`, `bearer`), `harnesses` or `floating` to a server of the plugin. It cannot replace what the plugin sets.

A package that has only `.claude-plugin/plugin.json` is not a neutral plugin. You can use its `skills/` directory in `[skills.<label>]` and declare its servers yourself.

## Differences between the harnesses

### OMP

OMP (`omp`) gets its servers in `~/.omp/agent/mcp.json` and reads the skills in `~/.agents/skills/`.

- **The file must be plain JSON.** OMP ignores all of it for one comment or one trailing comma. With a byte order mark, it forgets which servers you have disabled. `attach` refuses such a file. If you add one of these later, `status` and `detach` still work, but OMP does not read the file as you mean it.
- **OMP also reads `~/.omp/agent/.mcp.json`.** Of two servers with one name, it takes the one in `mcp.json`, so yours would no longer start. `attach` refuses a Library with a server that you have there. It also refuses one with a new server for OMP if this file is a symlink or larger than 1 MiB, because Kleya does not read it then.
- **Literal values arrive as you wrote them.** OMP would run a value that begins with `!`, and replace one that is the name of a variable. Kleya writes them so that it does neither. The literals in `env` therefore show in the list of processes, like `args`. A header with an empty value is refused, because OMP leaves it out.
- **OMP prefers its own tools.** Depending on its settings, it leaves out servers of Exa, servers that control a browser and a server with the command `node_repl`. It also starts only one of two servers that are the same. `kleya library check` has a note for each.
- **Sessions share servers.** A background process of OMP starts each server and gives it to every session. A session gets a server of its own for another credential only if the variable has a word such as `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `AUTH` in its name. With any other name, such as `DATABASE_URL`, it can get the server of an earlier session, with the old value or one that this session was not given. Choose names with such a word. A server can run on for 5 minutes after the last session. After a credential changes, end every session and wait until `omp ps` no longer lists the server, or run `omp ps stop <name>`.
- **In your home directory, OMP also reads `~/.codex/config.toml`,** as the file of a project. It then starts servers that are there only for Codex, and resolves their values by its own rules: a literal or a credential that begins with `!` runs as a command. Start OMP in the directory of a project.

### Kiro

Kiro CLI (`kiro`) gets its servers in `~/.kiro/settings/mcp.json`, and its own copy of the skills in `~/.kiro/skills/`. Kiro has two engines, and they differ in what follows. Without `--v3` or `--v2`, a session in a terminal uses V3, and a run with `--no-interactive` uses V2, if you have not set `chat.agentEngine`.

- **Keep `mcp.json` free of comments and trailing commas.** V3 reads such a file. V2 and the command `kiro-cli mcp` ignore all of it, and your own servers with it. A run with V2 does not say so. The same goes for a byte order mark. Kleya writes none of these and leaves yours in place. `use`, `attach` and `status` warn on stderr of such a file, and their exit code stays the same. In [one project](#use-it-in-one-project), the whole file is that of Kleya, so `status` also calls it `modified`.
- **See what Kiro has** with `kiro-cli mcp list`, without a scope. `kiro-cli mcp list global` shows only the servers of your custom agents.
- **V2 offers only one of several tools with the same name.** If two servers have a tool `search`, you cannot tell which one it takes. V3 offers both.
- **A running session picks up a change** of `mcp.json` by itself. It then starts a new server with the environment that the session already has. A credential that is delivered later needs a new session.
- **Without its credential, a header has the text `${KLEYA_MCP_…}`,** which is no secret. The server answers that you are not allowed in.
- **A custom agent of Kiro** knows the skills. It gets the servers only with `"includeMcpJson": true`. V3 also starts all servers for an agent with `"tools": ["*"]`, even if it says `"includeMcpJson": false`. With V2, the `tools` of the agent must name the server too, for example `"@docs"`, or be `["*"]`.
- **An organization can limit Kiro** to the servers of its own registry. Kleya cannot see that.

### Sessions without a terminal

Kleya installs a server and never approves its tools. In a session that nobody can answer, for example with `kleya node harness` in a script, the harness decides:

| Harness | Without an approval | How you allow the server `docs` |
|---|---|---|
| Antigravity CLI | The call is denied, the run goes on and exits `0` | `"permissions": {"allow": ["mcp(docs/*)"]}` in `~/.gemini/antigravity-cli/settings.json` |
| Kiro CLI | The call is denied, the run goes on and exits `0` | `--trust-tools=@docs`, or with `--v3` a rule in `~/.kiro/settings/permissions.yaml`, see below. V2 does not read that file |
| OMP | The call runs, because the default mode approves all tools | Nothing. In the modes `always-ask` and `always-ask-cached`, the call fails |

The row of Kiro CLI is checked with the real program. The others follow the documentation of the harnesses.

**Kiro CLI also asks before it reads a skill,** so in such a run it knows your skills and cannot use them. With `--v3`, these rules allow all tools of the server `docs` and the skill `review`:

```yaml
# ~/.kiro/settings/permissions.yaml
rules:
  - capability: mcp
    match: ["docs/*"]
    effect: allow
  - capability: skill
    match: ["review"]
    effect: allow
```

V2 reads a skill with its tool `read`. Allow that for the directory of the skills in a custom agent, `~/.kiro/agents/worker.json`. `--trust-tools=@docs` has no effect with such an agent, so allow the server there too:

```json
{
  "name": "worker",
  "tools": ["read", "@docs"],
  "allowedTools": ["@docs"],
  "includeMcpJson": true,
  "toolsSettings": { "read": { "allowedPaths": ["~/.kiro/skills"] } }
}
```

Then start a run with this agent:

```sh
kiro-cli chat --v2 --agent worker --no-interactive "What does the skill review ask for?"
```

If you later run Kiro with V3, it adds fields of its own to `worker.json` and keeps a copy as `worker.json.bak`. The fields above stay.

### What is not checked yet

Kleya's output for a harness is checked with the real program, as far as that works without a login. Kiro CLI 3.14.0 was also checked with a login, on macOS with Apple silicon, with both engines. What nobody has seen yet is listed here:

| Harness | Not checked |
|---|---|
| Antigravity CLI | That it finds the skills, and a call of a tool with and without a permission |
| Kiro CLI | A run with a login on Linux, and a login with an API key |
| OMP | A call of a tool by a model |
| Grok Build | In a project: whether it asks before it starts servers, and that it finds the skills |
| All | The files of a project, and secrets of servers, on macOS |

## Files

- All contents are below the directory of the Library. To use a skill from a Git repository, copy it there or add a submodule. `.git` and `.DS_Store` are left out.
- Symlinks and special files are refused. Paths are printable ASCII without `\`, and no two differ only by case.
- Everything belongs to you or `root` and is not writable by your group or others. If `check` complains, run `chmod -R go-w <directory>`.
- The Library is not in a mounted Space, because every host that can write to the Space could change it.
- A Library has at most 16 MiB, 4,096 files, 128 skills, 32 servers, 32 plugins and 32 credentials.

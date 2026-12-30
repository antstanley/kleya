# Change: Use a Library on the operator's own machine and in one project

**Status:** Merged · **Merged:** 2026-12-30 · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** cli, nodes, architecture

`kleya library use NAME` will give the harnesses on the operator's own machine the skills, MCP servers and plugins of a Library, and `kleya library use --none` will take them away and bring back what was there before. With `--project`, the same will hold for one project only, so that two projects that are open at once have different sets. Neither will need a Node, a Space, `kleyad` or a cloud account. The code that applies a Library on a Node will move to a crate that `kleya` and `kleya-noded` share, so that both follow the same rules.

> **As built.** The canonical pages are [Library of Skills, MCP Servers and Plugins](../../nodes/specs/06-library.md) and [Library on This Machine](../../cli/specs/04-local-library.md). Where a block below differs from them, they are right. Pull request 5 corrected four points:
>
> - An empty directory alone does not keep a project away from a server with a secret. If `npx` or a script of npm has started the harness, its environment has the registry and the `node-options` of the project, and `node_modules/.bin` in the `PATH`. `start-server` removes them.
> - A server of a plugin without a `cwd` starts in the root of the plugin, not in the empty directory. That root is a part of the stored contents, which are checked.
> - In `kleya library run`, a program with a value that is issued anew starts through `start-server` too. The harness has the value in a variable, but the program starts outside the project.
> - `start-server` takes no lock, but for a run it looks whether the harness still has that of the run. Otherwise the permission would outlive a `kleya` that was killed.

---

## Motivation

A Library describes the tools of a coding agent once for seven harnesses, but Kleya installs it on Nodes only. On the machine where the operator wrote it, every harness still has to be set up by hand, in its own place and format. Whoever has no Node gets nothing from a Library at all.

Work on several projects makes this worse. One project needs the issue tracker of a team, another a database server that has no business in the first one, and every server that a harness loads takes room in its context. Operators want to change the set in one step, and to have a different one in each project, without a risk for the settings that they already have.

---

## Affected spec pages

The change starts from the branch `feat/library-kiro` (commit `11ddbac`), which will be in `main` soon and has all seven harnesses. Quotes and line numbers are from there. Of that branch, `main` has the attach to Nodes and the launch with a Library, and does not have OMP and Kiro yet.

When this was written, the page `06-library.md` did not exist. Its text was a block of [Attach a Library of skills, MCP servers and plugins to Nodes](2026-12-26-node_library.md), changed by [Serve OMP and Kiro from a Library](../2026-12-27-library_harnesses.md). The first is merged together with this one. Of the second, the blocks are applied, and it stays open for a check that is left.

| Canonical page | Nature of change |
|---|---|
| `.specs/cli/specs/04-local-library.md` | New page: use, status, projects, credentials and `run` on this machine |
| `.specs/nodes/specs/06-library.md` | Project files are now written on request; refers to the new page |
| [`cli/README.md`](../../cli/README.md) | Row for the new page |
| [`cli/specs/00-overview.md`](../../cli/specs/00-overview.md) | Goals 3 and 5: a server of a Library can get its secret without a question, and a Library needs no daemon |
| [`cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md) | `use`, `run`, `status --here`, their requirements and exit codes |
| [`02-cli-surface.md`](../../02-cli-surface.md) | Subcommands, output, SIGINT |
| [`03-configuration.md`](../../03-configuration.md) | `default_library` has no effect on this machine |
| [`07-error-model.md`](../../07-error-model.md) | `kleya library run` passes on the status of the harness |
| [`08-testing.md`](../../08-testing.md) | Coverage |
| [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md) | A stored secret for an MCP server on this machine |
| [`architecture-principles.md`](../../architecture-principles.md) | New crate `library-store` |
| [`cli/specs/canonical-types.schema.json`](../../cli/specs/canonical-types.schema.json) | `LibraryNodeStatus` also describes this machine and a project |
| [`nodes/specs/canonical-types.schema.json`](../../nodes/specs/canonical-types.schema.json) | Two causes in `LibraryItem` |

---

## Proposed changes

### `.specs/cli/specs/04-local-library.md` (Add, new page)

> # 04 — Library on This Machine
>
> **Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** cli
>
> **Read first:** [`../../nodes/specs/06-library.md`](../../nodes/specs/06-library.md) for the manifest, the adapters, ownership, conflicts and interrupted changes. They hold here too, except where this page says otherwise.
>
> `kleya library use` installs a [Library](../../nodes/specs/06-library.md) for the harnesses on the machine where it runs: for the whole user, or for one project. It needs only `kleya` and the Library. It reads no cloud setting, asks for no login and starts no daemon.
>
> ---
>
> ## Commands
>
> ```text
> kleya library use <LIBRARY> [--project[=DIR]] [--harness NAME]... [--follow-links]
>                   [--dry-run] [--force] [--json]
> kleya library use --none [--project[=DIR]] [--dry-run] [--force] [--json]
> kleya library run <LIBRARY> [--without-skills] -- <HARNESS> [ARG]...
> kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]
> ```
>
> `<LIBRARY>` is a name or a path as for `kleya library check`, and is checked in the same way. A relative path is recorded as an absolute one. The Library must not lie in a mounted Space.
>
> `--harness` limits the set to some harnesses of the Library. A harness that the Library leaves out is refused (`2`). The set always covers what the last `use` said: what an earlier one installed for other harnesses is removed. The shared directory `.agents/skills/` is written only if a harness of the set reads it.
>
> A **set** is what one `use` installed. The user has at most one, and each project has at most one. A second `use` replaces the set of the same place, `use --none` removes it, and `use --none` without a set is a success. The set of a project is added to that of the user.
>
> `use` prints one row for the outcome and one for each item that changes or is in conflict, like `attach`. After a change, stderr says for each harness whether a running one notices, and what remains to be done.
>
> ## What `use` never does
>
> - **Overwrite something of the user.** A skill, a server or a file of the same name that Kleya did not write is the conflict `exists`, also if it is equal and also with `--force`. A directory with the name of a skill of the Library is one too, even if it holds no `SKILL.md`. A conflict refuses the whole `use`, and the message names the item, its path and `--harness`. What a script of a skill left behind is no conflict: a directory with nothing but `__pycache__` directories, and in a project the `.gitignore` of Kleya.
> - **Act on a default.** `default_library` is for `kleya launch`. `use` always needs a name.
> - **Approve something in a harness.** Where a harness asks whether it may trust a folder or start a server, the operator answers. stderr says which harness will ask.
> - **Install a harness, a runtime or a server,** or start one.
> - **Touch a plugin manager or marketplace of a harness.** Plugins that the user installed there stay. A plugin of the user called `kleya-library` or `kleya-project` is the conflict `exists`.
>
> ## State
>
> | Path | Contents |
> |---|---|
> | `~/.config/kleya/in-use/user/` | Set of the user |
> | `~/.config/kleya/in-use/projects/<id>/` | Set of a project. `<id>` is 16 random bytes as hex, made at the first `use` and kept until `use --none` |
> | `~/.config/kleya/in-use/run/` | What `kleya library run` gives to a harness |
>
> Each set has the ownership record, the journal and the stored contents of the [Library page](../../nodes/specs/06-library.md#attach), `originals/`, and an empty directory in which servers with a secret start. The record also has the path from which the Library was read, the harnesses, and the real directory of each harness. For a project, `project.json` beside it has the real path, device, inode and time of creation. It is there before the first file is in the project, and goes last, so that a set which was stopped is found. `in-use/` has a `.gitignore` with `*`, because `~/.config` is a repository for some operators and `originals/` can hold secrets. Directories have mode `0700` and files `0600`, or `0700` for programs. The places are the same on Linux and macOS. `use --none` removes the state, and every directory that `use` created and that is empty then. `in-use/created.json` lists those above the state, so that the last set removes what the first one created.
>
> **Lock.** Every command that reads or changes a set holds an exclusive `flock` on the home directory itself, and for a project also on its root, in this order. The search of a history comes before the locks, because it can take long. The lock leaves no file and ends with the process. `status` takes none if there is no state, and creates nothing. A command waits up to `LIBRARY_LOCK_WAIT_SECONDS` and then exits `74` without a change. So does one on a file system without such locks. `use` asks its question about secrets before it takes the lock. Afterwards it compares everything again, and what has changed meanwhile counts. `run` holds the lock only until the harness starts. `start-server` takes none, because the record is replaced atomically.
>
> For a request about a Library, `kleya-noded` takes the lock of its home directory too, before its own, so a Node and an operator who share an account exclude each other. If it does not get it in the same time, the request fails. Before any other request it finishes an interrupted change only if the lock is free, so that no program waits for a `use`. Where the file system has no such lock, it works without it.
>
> **Interruption.** The rules for [interrupted changes](../../nodes/specs/06-library.md#interrupted-changes) hold. The next `use` or `status` of the same place completes the change or undoes it. SIGINT before the first write changes nothing. After it, the change is completed first. A failed write, such as on a full disk, leads back to the state before. If there is no room for that either, the journal and the originals stay, the command says so (`74`), and the next one goes on from there. If the record or the journal cannot be read, every command says where it is (`74`) and changes nothing, so that the originals stay.
>
> ## Bringing back what was there
>
> Merging an entry into a file can change its layout, for example when a JSON object was on one line. A Node accepts that. Here, Kleya keeps more:
>
> 1. Before the first change of a configuration file that exists, `use` copies its bytes to `originals/`, and records the digest of what it writes.
> 2. If the file still has that digest at the next `use`, or is the original again, for example after a checkout of a repository, the new set is merged into the original. At `use --none`, the original bytes are written back.
> 3. If somebody else has changed the file since, the original is out of date and is deleted. Kleya then changes only its own entries, as on a Node. All values and comments of others stay, the layout can differ from the first one, and stderr says so.
>
> An original can hold a secret that the user keeps in the configuration of a harness. It has mode `0600`, is never printed, and is deleted with the set.
>
> The new file gets the mode, group, extended attributes and access list of the one that it replaces. A file with a second hard link is the conflict `path`, because a replacement would cut the link.
>
> **A harness that writes at the same moment.** Kleya exchanges the new file with the old one in one step, and then looks at the file that it took out. If that is not the one that it had merged, a harness has written in between, and Kleya merges again from what that harness wrote, at most `LIBRARY_MERGE_ATTEMPTS_MAX` times in all. Then the last file of the harness is put back, and the command fails (`74`). On a file system that cannot exchange two files, Kleya looks right before the rename, as a Node does, and a write between the two is lost.
>
> After the last write, `use` and `use --none` read every configuration file again, and merge again if a running harness has written back an old copy. If a harness does so after `use`, `status` reports `drifted`, and the same `use` with `--force` puts the entries back. If it does so after `use --none`, entries of Kleya are in the file again that lead nowhere, and the next `use` reports them as `exists`. stderr therefore advises ending the harnesses of the set before `use --none`.
>
> `use --none` refuses to remove an item of Kleya that was edited, unless `--force` is given. It removes the data directories of plugins, which a change to another Library keeps. `--dry-run` names them.
>
> ## Links and moved directories
>
> **Links.** Many operators keep `~/.claude`, `~/.codex` or `~/.agents` in a repository and link to it. A link on the way to an item is the conflict `path`, as on a Node, and the message shows where it leads. With `--follow-links`, Kleya resolves the links once, prints each real directory, and records it. Later commands use the record and need no option. The files then appear in that repository, and stderr says so. A target that belongs to another user, cannot be written, or lies in a mounted Space stays a conflict, and stderr does not offer the option for it. If two places lead to the same directory, for example `~/.claude/skills` to `~/.agents/skills`, each item is written and recorded once. If the home directory itself or a directory of a harness in it is a repository, stderr says that the files appear there, also without a link. A link outside the home directory that belongs to `root`, such as `/tmp` on macOS, is always followed.
>
> Together with `--project`, `--follow-links` is refused (`2`), and any link below the root is a conflict. The links of a project come from its repository, and one of them could lead to any file of the operator.
>
> **Variables.** `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME` and `XDG_CONFIG_HOME` (for `opencode`) move the directory of a harness. `use` follows the value in its own environment, prints it, and records it. An empty value counts as none. A value that is not an absolute path, and the variables of `omp` (`PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE` and `PI_PROFILE`), are the conflict `machine`. Project files do not depend on these variables.
>
> If a variable or a link leads elsewhere at a later command, `status` reports `drifted` and names both directories. The next `use` removes the items from the recorded directory and installs them in the new one. For a link that leads elsewhere, it needs `--follow-links` again. `use --none` works on the recorded directory.
>
> ## A machine that is also a Node
>
> `kleya-noded` can serve another operator, or the same one, under the same account. Its Library and the set of the user then meet in the same directories. Neither overwrites the other: an item with the same name is the conflict `exists` for the second one, and different names stand side by side. `use --none` never removes what a controller attached, and `detach` never removes what `use` installed.
>
> For `claude-code`, both need the plugin directory `kleya-library`. If both Libraries have servers for it, the second one is refused, and `--harness` can leave `claude-code` out. If the machine settings of the Node manage the configuration file of a harness, that file has changed for `kleya-noded`, and `kleya node configure` is refused until `use --none`. The secrets of a Library [cannot be stored](../../11-credentials-and-sso.md) on a Node, so its servers that need one are left out there.
>
> ## Projects
>
> The root of a project is the nearest directory at or above `DIR` and below the home directory that has `.jj` or `.git`, or else `DIR` itself. Outside of the home directory, the search ends at `/`. `DIR` is the current directory if it is not given, and always follows a `=`, so that the name of a Library is never taken for it. A Git worktree and a workspace of `jj` are projects of their own, so each can have its own set. The home directory, a directory above it, and `/` are refused. Directories are compared by device and inode, not by their names, which differ on macOS by case and by links such as `/tmp` and `/var`. A project in a mounted Space or in a [local copy](../../spaces/specs/08-local-copy.md) of one is refused too, because the files would reach other hosts that do not have what they refer to. So is one with a Space mounted at a place of the set, such as `.agents`. The message names `kleya library run`.
>
> A directory has the set that was made for its path if it is the same directory, by inode and time of creation, or if one file of the set is there as Kleya wrote it. The second covers a backup that was put back. After a project was moved, `kleya` finds its set again if nothing is left at the recorded path, and the directory is the same and has every file of the set as Kleya wrote it. A new project at the old path gets a set of its own. A copy of a project has the files of Kleya but no set: they are the conflict `exists` there, and the message says that they can be deleted. `status --here` shows a set whose project is gone, and `use --none --project=DIR` with the old path removes its state.
>
> ### Files
>
> | Harness | Skills | MCP servers | Asks for trust | Started in a subdirectory |
> |---|---|---|---|---|
> | `claude-code` | `.claude/skills/<name>/` | Plugin directory `.claude/skills/kleya-project/` | Yes, for the folder and for each server | Finds the skills, not the servers |
> | `codex` | `.agents/skills/<name>/` | `.codex/config.toml` | Yes, for the folder | Finds both if the root has `.git` |
> | `opencode` | `.agents/skills/<name>/` | `.opencode/opencode.json` | No | Finds both |
> | `grok` | `.grok/skills/<name>/` | `.grok/config.toml` | Not known | Finds both if the root has `.git` |
> | `omp` | `.agents/skills/<name>/` | `.omp/mcp.json` | No | Finds the skills, not the servers |
> | `antigravity` | `.agents/skills/<name>/` | `.agents/mcp_config.json` | Yes, at its start | Finds both |
> | `kiro` | `.kiro/skills/<name>/` | `.kiro/settings/mcp.json` | Yes, for the folder | Not known |
>
> stderr names each harness that asks, and each that has to be started in the root. The rows of `antigravity` and `kiro` follow the documentation, because both do nothing before a login.
>
> **Claude Code in a worktree.** A Git worktree without a `.claude/skills` directory shows the skills of the main checkout, so also those of its set. A set with `claude-code` in the worktree ends this. A session that the desktop app starts in a worktree reads project configuration from the main checkout. `use --project` in a worktree says so on stderr.
>
> **OMP reads the files of others.** In its current directory, it also starts the servers in `.codex/config.toml` and `.opencode/opencode.json`, whether or not the Library names `omp`. If a server of the set is there and not in `.omp/mcp.json`, stderr says so. OMP runs a value of `env` or of a header that begins with `!` as a shell command. `use --project` therefore refuses such a literal (`2`) in a server that it would write for `codex` or `opencode` and not for `omp`.
>
> ### Never in a commit
>
> The files of a set belong to one operator and one machine. Kleya keeps them out of the repository:
>
> - **It only creates files.** A configuration file that exists in the project is the conflict `exists`, whoever wrote it, also under the other name that OpenCode allows. Merging would put a change into a file that the team shares. The one exception is a `.gitignore`, below.
> - **It refuses what the repository knows.** Before it writes, Kleya looks for the directory of each skill and for every other path of the set in the index and in every commit that a branch, a tag, another reference or a working copy leads to, also those that `jj` keeps. A commit that only the reflog of Git still has is not looked at. One that was ever tracked, or on macOS one that differs only by case, is the conflict `tracked`. The search needs `git`, contacts no other host and runs no program that the repository names. If it does not end within `LIBRARY_HISTORY_SEARCH_SECONDS`, if there is no `git`, or if a partial clone lacks the directories of old commits, the `use` is refused. The search covers the nearest repository at or above the root, which can also be the home directory. If that is one of Git and of `jj` at once, both are asked. Without a repository, no search and no `git` is needed. A submodule or another repository on the way to a file of the set, such as one at `.agents`, is not searched, so the `use` is refused (`2`). A submodule that is not checked out, or a file or link in the index at the place of such a directory, is the conflict `tracked`.
> - **Every file is ignored from the start.** The directory of each skill and of the plugin gets a `.gitignore` with `*`. Any other directory gets one that names the files of Kleya in it, its temporary file and itself, and nothing else, so that a file that the user adds there later is not hidden. The `.gitignore` is written before every other file, appears with all of its text at once, and is removed after them. A new directory appears together with its `.gitignore`, because `jj` looks for that file before it lists the directory. In a directory that was there before, `jj` can still record it if it looks at that moment. In the directory of a skill it stays if something that Kleya did not write is left there, such as the cache of a script, and stderr names the directory. A directory above it that was there before the `use` stays too. `.git/info/exclude`, the ignore file of the user and the `.gitignore` files of the team stay as they are.
> - **It holds for `jj` as for Git.** `jj` reads the same `.gitignore` files, in every workspace, without a colocated Git repository and with any `snapshot.auto-track`.
>
> OpenCode writes `node_modules`, `package.json` and lock files into `.opencode/`, and a `.gitignore` that hides them and itself, unless there is one. The `.gitignore` of Kleya in `.opencode/` therefore names them too, and stays after `use --none` if one of them exists. OpenCode also adds `"$schema"` to a configuration file without it, so Kleya writes that key itself. Otherwise the file would be `modified` after the first start. If a `.gitignore` that is not tracked and hides itself is there already, Kleya adds its lines between two comments, and takes them out again. Any other `.gitignore` in such a directory is the conflict `exists`.
>
> After the last write, `use` looks at the index, or in `jj` at the commit of the working copy, once more. If another program has added a path of the set meanwhile, the change is undone, and the message says how to end the tracking (`74`). `jj` keeps what it has recorded, so `use` is refused as `tracked` until its old operations are abandoned and collected.
>
> **What remains.** A commit that is fetched later, also one that a shallow clone does not have yet, can have a file at a path of Kleya. Git then replaces the ignored file without a word. `jj` keeps the file of Kleya and shows it as a change of the tracked one, so the next commit would contain it. If the commit has a `.gitignore` at a path of Kleya, the files that Kleya's own one hid appear in `git status`, and `git add --all` takes them along. `status` reports such a path as `tracked`, and the next `use` is refused. A file there that is no longer the one that Kleya wrote belongs to the repository: Kleya gives it up, and neither overwrites nor removes it, also with `--force`. Otherwise `use --none --project` removes the file, and stderr names it, because the next commit would delete that of the repository. `jj restore` brings that one back. `status` looks only at the index or at the commit of the working copy, not at the history. `git add --force` also adds an ignored file, and a program that packs a directory without asking Git, such as `docker build`, takes the files along. No file of Kleya holds a secret. Whoever needs a guarantee uses [`kleya library run`](#starting-a-harness-without-files).
>
> `git clean -x` deletes ignored files. `status` then reports `drifted`, and `use` with `--force` puts them back.
>
> ### The same name twice
>
> | Situation | Result |
> |---|---|
> | A server of the project has the name of a server of the user | That of the project counts in `codex`, `opencode`, `grok` and `omp`, and by its documentation in `kiro`. For `antigravity` it is not known. Claude Code loads both, because each belongs to its plugin |
> | A skill of the project has the name of a skill of the user with other contents, and the set covers `claude-code` | Conflict `hidden`: Claude Code would use the one of the user. It is not looked for if `~/.claude/skills` leads into a mounted Space |
> | The same in another harness | Allowed. Codex and OMP offer both. In `opencode`, `antigravity` and `kiro`, that of the project counts. For `grok` it is not known |
> | Another project file that a harness of the set reads has a server of the same name, such as `opencode.json` in the root, `.mcp.json` for `grok`, or one of the files of other harnesses that `omp` reads | Conflict `exists`. A file that cannot be read is a conflict with its cause |
>
> The plugin directory of a project is called `kleya-project`. A Library with a skill of that name is refused for a project (`2`).
>
> A skill that is added to the user later can hide one of a project. `status` in the project reports it as `hidden`.
>
> ## Starting a harness without files
>
> `kleya library run <LIBRARY> -- <HARNESS> [ARG]...` starts a harness in the current directory with the Library, for this one process. It writes nothing into the project or the configuration of the harness, and needs no repository, so it also fits where a file of the team is in the way, and in a Space. The set is added to those of the user and the project.
>
> | Program | How it gets the Library | Skills |
> |---|---|---|
> | `claude` | `--plugin-dir` | Yes, as `kleya-library-run:<name>` |
> | `opencode` 1 | `OPENCODE_CONFIG_DIR`. Refused if it is set already | Yes |
> | `codex` | `-c mcp_servers.<name>=…` | No |
> | `opencode` 2, `grok`, `omp`, `agy`, `kiro-cli` | Refused (`2`) | |
>
> `<HARNESS>` is the name of a program on the `PATH` or its path, and its file name says which harness it is. One that is not found, or that the set has nothing for, is refused (`2`). `opencode --version` says which version it is, within `LIBRARY_HARNESS_VERSION_SECONDS`. For `codex`, the definitions of the servers are arguments, which other users of the machine can see in the process list. They hold no secret.
>
> A Library with skills is refused for `codex`, unless `--without-skills` says that this is intended. OpenCode 2 runs the servers in one background service for all projects, so a set for one process is not possible there. Each other program is added when a check has shown that it reads servers and skills from outside the project.
>
> Codex and OpenCode merge two servers of one name field by field. If a file of the user or the project, or one that a variable or a profile names, has a server with the name of one in the Library and with a field that this one does not replace, `run` is refused (`2`). So is every server of the same name in `OPENCODE_CONFIG_CONTENT`, which counts more than the Library.
>
> `kleya` stays beside the harness, passes signals on, stops and continues with it, reserves stdout for it and returns its status. What it made for the harness has a lock of its own, which `kleya`, the harness and all that the harness starts keep open. So it stays as long as one of these processes runs, also if `kleya` was killed. `kleya` removes it after the harness has ended, or else the next `use` or `run` does.
>
> ## Credentials for MCP servers
>
> A server of the Library can name a [stored secret](../../11-credentials-and-sso.md). Files hold no secret here either.
>
> **A program that the harness starts.** Its entry starts `kleya library start-server <SET> <SERVER>` in place of the command. `<SET>` is `user` or the `<id>` of a project or of a run. `kleya` takes the command, arguments, variables and directory from the stored contents of the set, not from the entry, and compares them with the permission in the ownership record. Then it reads the secret, as at every start, sets it as the variable that the server's `env` names, for this process only, and replaces itself with the command. No launcher and no variable `KLEYA_MCP_…` is involved, so neither the harness nor its other servers get the value from their environment. `start-server` writes nothing to stdout, which belongs to the server, and never asks. If the secret is missing or the Keychain would have to ask, it ends with a message on stderr, and the harness shows a server that did not start.
>
> The entry names `kleya` by the absolute path under which the `PATH` has it, without resolving links, so that an update keeps it valid and a harness that a desktop starts finds it. If nothing is there any more, `status` lists the server under `missing_commands`.
>
> **Its directory.** A server that gets a secret and has no `cwd` starts in an empty private directory of its set, not in that of the harness. In a project, the files of the repository would otherwise decide what gets the secret: `npx` runs a package from `node_modules` there if name and version match, and an `.npmrc` there can name another registry. This also holds in a folder that the operator has not trusted, because a server of the user starts there too. A server learns the project from the harness, through the roots of MCP. `use` names each server to which this applies.
>
> **The question.** `use` asks once for all secrets, before it changes anything:
>
> ```text
> These programs on this machine can read and keep these secrets whenever a harness starts them, and each works until its issuer ends it:
>   docs    9c04e7a15d2b8f36  for docs (npx -y @example/docs-mcp@2.1.0)
>   deploy  51be07d3c9a8f264  for deployment-api (./bin/deployment-api)
> Allow this for user library 'team' until it is changed or removed? [y/N]
> ```
>
> A refusal, or a missing terminal, changes nothing and exits `10`. The permission belongs to one set. It has the name of the secret and the same digest of the server's whole definition as [an approval](../../nodes/specs/06-library.md#credentials-for-mcp-servers), so `use` asks again only for a server that is new or was changed. A new value under the same name needs no question. `kleya creds remove` ends the use of the secret at the next start. A server that runs keeps the value.
>
> **What gets no secret from `use`.** A header of an HTTP server, because the harness itself would have to hold the value, and a value that is issued anew, because it needs a person at each start: a preset such as `github` or `aws`, and any other name for which [another source comes before the stored secret](../../11-credentials-and-sso.md). `start-server` never asks such a source. `use` leaves these servers out, names them, lists their variables in `credentials_needed`, and exits `1`. Everything else is installed. For `claude` and `opencode` 1, `kleya library run` asks and gives both kinds to the harness in the variables that a Node uses. For `codex` it leaves them out, like `use`. A stored secret for a program goes through `start-server` in `run` too, and that permission ends with the run.
>
> **What this protects against.** A secret does not get into a file of a harness, an argument, a log or a repository, and a changed entry does not get it without a question. It is no protection from other programs of the same user. They can start the server, change the ownership record, or on Linux read the stored secret itself. So can every program that a repository makes a harness start. A server without a secret starts in the directory of the harness, and what is said above about `npx` holds for it as for every server that an operator enters by hand.
>
> ## Changing the set while a harness runs
>
> A server that runs is not stopped. The stored contents of the set before are kept until the next change, so its files stay. stderr gives this advice for each harness of the set:
>
> | Harness | Skills | MCP servers |
> |---|---|---|
> | `claude-code` | At once | `/reload-plugins` |
> | `codex` | At once | Restart |
> | `opencode` | Restart | Restart. For version 2, `opencode service restart` |
> | `grok` | Restart | `/mcps`, then `r` |
> | `antigravity` | Restart | Open `/mcp`, which reads the configuration again |
> | `kiro` | Restart | At once, by itself |
> | `omp` | Restart | `/mcp reload` |
>
> The table follows the documentation of the harnesses. Restart stands where it says nothing, and is right for all of them.
>
> ## Status
>
> `kleya library status` prints this machine first, then the project of the current directory if it has a set, then the paired Nodes. `--here` leaves the Nodes out and lists the sets of all projects. With `--node`, only the named Nodes are shown. `--here` together with `--node` is refused (`2`). If no Node is paired, or with `--here`, `kleyad` is not started.
>
> The [states](../../nodes/specs/06-library.md#status-and-drift) are those of a Node. The digest is compared with the Library that is named, or else with the one at the recorded path. If that cannot be read, the state is `unknown`. If the set cannot be read, for example because another command has the lock, it is `unreachable`, with the reason. A path that is `tracked` or `hidden` makes a project `drifted`. A project without its directory is `unreachable`. `none` for this machine counts as a problem for the exit code only with `--here`.
>
> ## Compared with a Node
>
> | | Node | This machine |
> |---|---|---|
> | Digest, adapters, ownership, journal | Same | Same |
> | `--dry-run`, `--json`, exit codes | Same | Same, and `10` for a refused question |
> | `--force` | Only for what Kleya wrote | Same |
> | Links, moved directories | Refused | Followed with `--follow-links`, or as the variables say |
> | Bytes of a configuration file after removal | Layout can differ | As before, if nobody else changed the file |
> | A write of a harness between the last look and the rename | Lost | Kept, where the file system can exchange two files |
> | Credentials | In memory of `kleya-noded`, until an end | Read at each start, as long as the set is in use |
> | Projects | No | Yes |
> | `default_library` | At a launch | No effect |
>
> ## Outside the scope
>
> - Hooks, commands, subagents, rules and every other setting of a harness.
> - Fetching a Library from Git or a registry.
> - Installing or updating harnesses, runtimes and servers.
> - Configuration of `root`, of a managed device or of an organisation, which can overrule a Library.
> - Answers to questions of a harness about trust and tools.
> - Project sets on Nodes, more than one set in one place, and Windows outside WSL.
> - Choosing a set by a file in the project, or on entering a directory.
>
> ## Limits
>
> The [limits of a Library](../../nodes/specs/06-library.md#limits) hold, and these in addition:
>
> | Constant | Value | Purpose |
> |---|---|---|
> | `LIBRARY_LOCK_WAIT_SECONDS` | `5` | Longest wait for another command that changes a set. Below the `10` seconds that `status` gives a Node, so that the Node can still say why it did not answer |
> | `LIBRARY_LOCK_RETRY_MILLISECONDS` | `20` | Time between two attempts to get the lock |
> | `LIBRARY_HISTORY_SEARCH_SECONDS` | `60` | Longest search of a repository for tracked paths |
> | `LIBRARY_HISTORY_ANSWER_BYTES_MAX` | `67_108_864` | What `git` or `jj` may answer to one question of this search. A `use` is refused beyond it |
> | `LIBRARY_GITIGNORE_BYTES_MAX` | `65_536` | Existing `.gitignore` to which Kleya adds lines |
> | `LIBRARY_HARNESS_VERSION_SECONDS` | `10` | Longest wait for `opencode --version` |
> | `LIBRARY_HARNESS_VERSION_BYTES_MAX` | `4_096` | What is read of its answer |
> | `LIBRARY_PROJECTS_MAX` | `256` | Projects with a set. One more is refused (`2`), and the message names `status --here` |
>
> Compile-time assertions: `LIBRARY_LOCK_WAIT_SECONDS < LIBRARY_STATUS_TIMEOUT_SECONDS`, `LIBRARY_LOCK_RETRY_MILLISECONDS < LIBRARY_LOCK_WAIT_SECONDS * 1_000` and `LIBRARY_GITIGNORE_BYTES_MAX < LIBRARY_CONFIG_BYTES_MAX`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The file system of the home directory and of the project has an atomic rename.
> - A harness reads the same places on macOS as on Linux.
>
> **Decisions**
>
> - *Files in the project.* **Written there and hidden, not only given at the start.** Most harnesses are started without `kleya`, also by an editor, and `run` serves only three of the seven. `run` covers the cases where a file must not be written.
> - *An ignore file beside each file.* **Not `.git/info/exclude`.** That file belongs to the user, is shared by all worktrees of a repository, and lies in different places for a worktree and for a workspace of `jj`.
> - *No merge into a project file.* **Conflict instead.** A change in a tracked file is what the operator must never commit by accident.
> - *Never follow a link of a project.* **`--follow-links` is for the user only.** A repository could otherwise choose which file of the operator Kleya writes.
> - *A server with a secret starts outside the project.* **An empty directory, unless `cwd` names one.** A repository that was only cloned could otherwise put its own program in the place of a pinned package and get the secret.
> - *A random name for the set of a project.* **Not a digest of its path.** The entries name it, a moved project keeps it, and a new project at the old path must not meet it.
> - *Trust stays with the operator.* **Kleya does not write a trust setting.** A harness asks because a folder can hold servers of somebody else, and these would be trusted too.
> - *Originals.* **A copy of the bytes, used only while the file is as Kleya left it.** Restoring it in any other case would undo a change of the user.
> - *Follow variables, but not links.* **A variable is a setting of the harness, a link can lead anywhere.** With the option, the operator sees the target once.
> - *Leave out a server without its secret.* **Install the rest and exit `1`.** A Node also takes a Library whose credentials are missing.
> - *A secret at each start.* **Not in the environment of the harness.** The harness is started without `kleya`, and this way only the one server gets the value.
> - *All harnesses by default.* **Also those that are not installed.** As on a Node, one that is installed later finds the Library.
> - *`use`, not `attach --here`.* **A verb of its own.** `attach` names Nodes and contacts them, and a missing `--node` must not change this machine.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/nodes/specs/06-library.md` → Supported harnesses (Modify)

Current text:

> Only the user-level configuration is written. A project's own configuration is never touched, and where a harness lets a project override the user level, it still does.

Becomes:

> On a Node, only the user-level configuration is written. A project's own configuration is never touched, and where a harness lets a project override the user level, it still does. The adapters also know the places in a project, which only [`kleya library use --project`](../../cli/specs/04-local-library.md#projects) uses.

### `.specs/nodes/specs/06-library.md` → Conflicts (Add)

After the sentence on `cause`:

> `tracked` and `hidden` occur only for a [project on the operator's machine](../../cli/specs/04-local-library.md#projects). A Node never reports them.

### `.specs/nodes/specs/06-library.md` → Attach (Modify)

Current text:

> Then it takes the lock that also protects the machine settings:

Becomes:

> Then it takes the [lock of the home directory](../../cli/specs/04-local-library.md#state), which `kleya library use` takes too, and after it the lock that also protects the machine settings:

### `.specs/nodes/specs/06-library.md` → Outside the scope (Modify)

Current text:

> - Project-level configuration, and configuration that belongs to `root`.

Becomes:

> - Project-level configuration on a Node, and configuration that belongs to `root`. On the operator's machine, a [project can have a Library](../../cli/specs/04-local-library.md#projects).

### `.specs/cli/README.md` → page table (Add)

After the row of `03-provisioning-and-orchestration.md`:

> | [`specs/04-local-library.md`](specs/04-local-library.md) | A Library on the operator's own machine and in one project, without a Node |

### `.specs/cli/specs/00-overview.md` → Goals (Modify)

Current text:

> 3. Enforce strict privilege separation: only short-lived interactive `kleya` invocations unlock operator keychains or run `stderr` consent prompts; root keys zeroize before `kleya` exits.

Becomes:

> 3. Enforce strict privilege separation: only short-lived interactive `kleya` invocations unlock operator keychains or run `stderr` consent prompts; root keys zeroize before `kleya` exits. The one exception is [`kleya library start-server`](04-local-library.md#credentials-for-mcp-servers), which reads a stored secret without a terminal, for a server that the operator has allowed to have it, and never unlocks a keychain.

Current text:

> 5. Support provider-free workflows (`kleya space ...`, `kleya daemon ...`, `kleya cap ...`, bare-metal/macOS Nodes) without installing any `kleya-node-<provider>` plugin or cloud configuration.

Becomes:

> 5. Support provider-free workflows (`kleya space ...`, `kleya daemon ...`, `kleya cap ...`, bare-metal/macOS Nodes) without installing any `kleya-node-<provider>` plugin or cloud configuration, and a [Library on this machine](04-local-library.md) without a daemon or a Node either.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Library (local)** | `kleya library check` | No | None |
> | **Library (Nodes)** | `kleya library attach\|detach\|status` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded` |

Becomes:

> | **Library (local)** | `kleya library check\|use\|run\|start-server`, `kleya library status --here` | No | None |
> | **Library (Nodes)** | `kleya library attach\|detach\|status` | Only if cloud lookup | Local `kleyad` + remote `kleyad` + `kleya-noded`. `status` needs none of them if no Node is paired |

### `.specs/cli/specs/01-command-tree.md` → Library (Modify)

Current text:

> kleya library status [<LIBRARY>] [--node HANDLE...] [--json]

Becomes, inside the same block:

> kleya library use <LIBRARY> [--project[=DIR]] [--harness NAME]... [--follow-links]
>                   [--dry-run] [--force] [--json]
> kleya library use --none [--project[=DIR]] [--dry-run] [--force] [--json]
> kleya library run <LIBRARY> [--without-skills] -- <HARNESS> [ARG]...
> kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]

Current text:

> | `status` | State of each named Node, or of every paired one |

Becomes:

> | `use` | Install, replace or remove a Library [on this machine](04-local-library.md), for the user or for one project |
> | `run` | Start a harness with a Library that applies to this process only |
> | `status` | State of this machine, of the project of the current directory, and of every paired Node, or of each named Node only |

Current text:

> | `attach`: the Library is in force, but a command is missing or a credential has no value | `1` |
> | `status`: a Node is neither `current` nor `unreachable`, or has a missing command or credential. A Node in the state `none` counts only if it was named | `1` |

Becomes:

> | `attach`, `use`: the Library is in force, but a command is missing, a credential has no value, or a server was left out for lack of one | `1` |
> | `status`: a Node, this machine or a project is neither `current` nor `unreachable`, or has a missing command or credential. `none` counts only for a Node that was named, and for this machine with `--here` | `1` |

After the last row of the same table:

> | `use`: the question about secrets was declined or could not be asked. Nothing is changed | `10` |
> | `use`: another command changes the set, or a write failed and the earlier state is back | `74` |

The paragraph after the table gets this at its end:

> `kleya library run` returns the status of the harness. If a harness or Library is refused, it exits `2` and starts nothing.
>
> `kleya library start-server <SET> <SERVER>` is for the entries that `use` and `run` write, and `--help` does not list it. It replaces itself with the [server](04-local-library.md#credentials-for-mcp-servers). If it cannot, it exits `2`, or `10` if macOS would have to ask, and stdout stays empty.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> kleya library <check|attach|detach|status> ...

Becomes:

> kleya library <check|use|run|attach|detach|status> ...

Current text:

> attaches it to paired Nodes, compares and removes it. See [Library](cli/specs/01-command-tree.md#library).

Becomes:

> uses it [on this machine](cli/specs/04-local-library.md) or in one project, attaches it to paired Nodes, compares and removes it. See [Library](cli/specs/01-command-tree.md#library).

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Current text:

> and `kleya library attach --json`, `detach --json` and `status --json` emit `CliEnvelope` list items;

Becomes:

> and `kleya library attach --json`, `detach --json`, `use --json` and `status --json` emit `CliEnvelope` list items;

Current text:

> - Foreground `kleya node exec`, `kleya node harness`, and `kleya space exec` reserve stdout for child bytes

Becomes:

> - Foreground `kleya node exec`, `kleya node harness`, `kleya library run`, and `kleya space exec` reserve stdout for child bytes

### `.specs/02-cli-surface.md` → SIGINT handling (Add)

After the paragraph on `kleya library attach`:

> SIGINT during `kleya library use` changes nothing if no file was written yet. Otherwise the change is completed first. Both exit `130`.

### `.specs/03-configuration.md` → Built-in defaults (Modify)

Current text:

> | `default_library` | `None` | Optional Library for `kleya launch`. Existing Nodes are not changed by it |

Becomes:

> | `default_library` | `None` | Optional Library for `kleya launch`. Existing Nodes and this machine are not changed by it |

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> Foreground `kleya node exec`, `kleya node harness`, `kleya connect`, and `kleya space exec` pass through child exit status

Becomes:

> Foreground `kleya node exec`, `kleya node harness`, `kleya connect`, `kleya library run`, and `kleya space exec` pass through child exit status

### `.specs/11-credentials-and-sso.md` → Stored secrets (Modify)

Current text:

> **Where it may go.** Only into the memory of one host for each consent: to the programs of one command, or to the `kleya-spaced` of the host that `kleya space creds sync` names.

Becomes:

> **Where it may go.** Only into the memory of one host for each consent: to the programs of one command, to the `kleya-spaced` of the host that `kleya space creds sync` names, or to [MCP servers on this machine](#secrets-for-mcp-servers-on-this-machine).

### `.specs/11-credentials-and-sso.md` → Secrets for MCP servers on this machine (Add)

A new section after "Deliveries of stored secrets":

> ## Secrets for MCP servers on this machine
>
> `kleya library use` can allow the servers of a Library to get stored secrets whenever a harness on this machine starts them. [Library on This Machine](cli/specs/04-local-library.md#credentials-for-mcp-servers) has the question, the permission and what gets no secret.
>
> This permission is no [approval in advance](#approval-in-advance): it allows no delivery to another host, is kept with the set and not below `creds/`, and has no end in time. It ends when the set is removed or the server is changed. It is the only consent that covers every start of a program from then on. No daemon holds the value, so there is no copy to wipe, and `kleya creds status` lists no delivery.
>
> `kleya library start-server` forbids its core dumps before it reads a value. On macOS it never lets the Keychain ask. After an update of `kleya`, `kleya library status` on a terminal finds this out and lets macOS ask there.

### `.specs/architecture-principles.md` → Workspace layout (Modify)

Current text:

> │   ├── node-daemon/                 # `kleya-noded` binary: remote Node machine/job/PTY/copy capability daemon

Becomes:

> │   ├── library-store/               # applies a Library to a home directory or a project: ownership, merge, journal, lock
> │   ├── node-daemon/                 # `kleya-noded` binary: remote Node machine/job/PTY/copy capability daemon

Current text:

> │       ├── src/library.rs           # library check / attach / detach / status flows

Becomes:

> │       ├── src/library.rs           # library check / use / run / attach / detach / status flows

Current text:

> │   ├── library.md                   # skills, MCP servers and plugins on Nodes

Becomes:

> │   ├── library.md                   # skills, MCP servers and plugins on this machine, in projects and on Nodes

### `.specs/architecture-principles.md` → Dependency graph (Modify)

Current text:

> node-daemon (kleya-noded)    -> node-core, kleya-ipc, kleya-core

Becomes:

> library-store                -> node-core, kleya-core                        (local files only)
> node-daemon (kleya-noded)    -> library-store, node-core, kleya-ipc, kleya-core

Current text:

> kleya-cli (kleya)            -> kleya-core, kleya-ipc, kleya-auth-aws, node-core, space-core

Becomes:

> kleya-cli (kleya)            -> kleya-core, kleya-ipc, kleya-auth-aws, library-store, node-core, space-core

After workspace dependency rule 5:

> 6. `library-store` is the only crate that writes a Library into a home directory or a project. The adapters in `node-core` stay pure. It imports no network, cloud or OS-mount crate, starts no program, and does not know `RemoteMachine`: `kleya-noded` passes in the variables and paths that its machine settings manage.

### `.specs/architecture-principles.md` → Hexagonal layering (Modify)

Current text:

> - **Adapter crates** (`kleya-net`, `kleya-auth-aws`, `space-s3`, `space-nfs`) isolate networking, session auth, S3 HTTP, and ONC-RPC/NFSv3 I/O behind typed ports.

Becomes:

> - **Adapter crates** (`kleya-net`, `kleya-auth-aws`, `library-store`, `space-s3`, `space-nfs`) isolate networking, session auth, the files of harnesses, S3 HTTP, and ONC-RPC/NFSv3 I/O behind typed ports.

### `.specs/08-testing.md` → Regression coverage (Add)

After the bullets on a Library:

> - Verify `kleya library use`, a change to another Library and `--none` for a user and a project on homes that have settings of every harness. After `--none`, all files have the bytes, mode, extended attributes and names from before. Cover a file without a last newline, JSON on one line, a byte order mark, and a file that a harness changed in between, whose new values stay.
> - Verify that `use` starts no `kleyad`, reads no cloud setting and ignores `default_library`, in a home directory without any file of Kleya.
> - Let every step of `use` and of `--none` fail as on a full disk, and end the process at every step, as for a Node. Run two `use` at once, and one beside a `kleya-noded` with the same home directory. The result is one of the two sets and no loss. While a `use` waits for an answer or for the lock, `kleya node exec` on this machine works.
> - Let a second program write a configuration file right before and right after the exchange, during `use` and `use --none`. Its values are in the file at the end, also after `LIBRARY_MERGE_ATTEMPTS_MAX` such writes. Do the same on a file system that cannot exchange files, with the write before the last look.
> - Verify that a cache which a script left in the directory of a skill stops neither a change between two Libraries and back nor a `use` after `--none`, and is not in `git status`.
> - Verify links to a directory and to a file with and without `--follow-links`, each variable that moves a directory, and a variable or link that leads elsewhere at the next command. Cover `~/.claude/skills` as a link to `~/.agents/skills`, a relative value, and a link in a project, which is refused with every option. Verify a second hard link, and on macOS an access list and names that differ only by case.
> - Verify that no file of a project set appears in `git status` or `jj status` at any step, in a Git worktree, a colocated `jj` repository, one without colocation, and a secondary workspace of each. Cover a `.gitignore` of the team that includes the path, `snapshot.auto-track = "all()"`, and a `.gitignore` of OpenCode that exists before `use` or files of OpenCode that exist at `--none`.
> - Verify the conflict `tracked` for a path in the index, in a commit of another branch, in one that only `jj` keeps, and in one fetched after `use`. After a switch to a branch that has the file, `use --none --force` leaves that file alone. Cover a path that only a merged and deleted branch had, one that differs by case on macOS, another file in the directory of a skill, and a shallow clone. A search that ends too late, one without `git`, and one in a clone without old trees refuse the `use`. So does a submodule at `.agents`, checked out or not, and a Space that is mounted there. The search contacts no host, runs no `core.fsmonitor` program and adds no operation to `jj`.
> - Run `jj status` in a loop beside `use --project`. No file of the set is tracked at the end, or the change is undone.
> - Verify that two projects and the user have different sets at once, that a moved project keeps its set, that a new project at the old path and a copy of the project do not get it, and that a home directory, a mounted Space and a local copy are refused as a project.
> - Verify that a secret is in no file, argument, log or output, and that a server gets it at each start only as the permission says. A changed command, argument, variable or plugin file gets none before a new answer. Without a terminal `use` changes nothing. In a directory with a package of the same name and version in `node_modules` and an `.npmrc`, a server with a secret starts neither that package nor asks that registry.
> - Verify that a literal that begins with `!` is refused for a project where OMP would run it, and that `use` writes `.agents/skills/` only for a harness that reads it.
> - Check project files, `run` and `start-server` with the real harnesses in `tools/library-harness-check`.

---

## Type changes

`LibraryNodeStatus` keeps its name and gets two required fields, and `node` can be `null`. A reader of the JSON that expects a Node in every item has to look at `place`. `LibraryItem` gets the causes `tracked` and `hidden`; `HarnessId` has the seven values of the base.

For the schema of the CLI:

```json
{
  "$comment": "Folds into .specs/cli/specs/canonical-types.schema.json. Changed: LibraryNodeStatus gains place and path, and node can be null.",
  "$defs": {
    "LibraryNodeStatus": {
      "description": "items of kleya library status, use, attach and detach --json. place says what the item describes. node is the handle of a Node and otherwise null. path is the home directory of this machine or the root of a project, and null for a Node. report is null and reason is set if there is no report. state is null for a change that was not made.",
      "type": "object",
      "additionalProperties": false,
      "required": ["place", "node", "path", "state", "report", "reason"],
      "properties": {
        "place": {"enum": ["machine", "project", "node"]},
        "node": {"type": ["string", "null"]},
        "path": {"type": ["string", "null"]},
        "state": {"enum": ["current", "outdated", "drifted", "unknown", "none", "unreachable", null]},
        "report": {
          "anyOf": [
            {"type": "null"},
            {"$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/LibraryReport"}
          ]
        },
        "reason": {
          "anyOf": [
            {"type": "null"},
            {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason"}
          ]
        }
      },
      "if": {"properties": {"place": {"const": "node"}}},
      "then": {"properties": {"node": {"type": "string"}, "path": {"type": "null"}}},
      "else": {"properties": {"node": {"type": "null"}, "path": {"type": "string"}}}
    }
  }
}
```

For the schema of the Nodes:

```json
{
  "$comment": "Folds into .specs/nodes/specs/canonical-types.schema.json. Changed: LibraryItem gains the causes tracked and hidden, and its description covers this machine.",
  "$defs": {
    "LibraryItem": {
      "description": "item is the directory of a skill or the configuration file, below the home directory or the root of a project, or absolute if it lies outside, and for an entry also # and its key. It can also be a variable of the machine settings or of the environment, or the stored contents. cause says why it is in conflict. A Node never sends tracked or hidden.",
      "type": "object",
      "additionalProperties": false,
      "required": ["item", "state"],
      "properties": {
        "item": {"type": "string", "minLength": 1, "maxLength": 160, "pattern": "^[ -~]+$"},
        "state": {"enum": ["create", "update", "remove", "modified", "missing", "conflict"]},
        "cause": {"enum": ["exists", "path", "owner", "syntax", "layout", "shape", "size", "ambiguous", "machine", "tracked", "hidden"]}
      },
      "if": {"properties": {"state": {"const": "conflict"}}},
      "then": {"required": ["cause"]},
      "else": {"not": {"required": ["cause"]}}
    }
  }
}
```

The ownership record of a set gets fields for the source path, the harnesses, the real directories, the digests of originals and the permissions. It is a private file like that of a Node and has no schema. Records of Nodes keep their form.

---

## Implementation notes

### What the user does

```bash
kleya library check team               # as today
kleya library use team --dry-run       # what would change, and what is in the way
kleya library use team                 # for every harness of this user
kleya library use data --project       # in addition, in this project only
kleya library status --here
kleya library use --none --project
kleya library use --none               # as it was before
```

The [quick start of the Library guide](../../../docs/library.md) will begin with this, before any Node. An operator needs `kleya` and one directory with a `library.toml` for it.

### Order of work

Each pull request is complete by itself and has its tests, user documentation and packaged skill.

1. **Move the store.** `crates/node-daemon/src/library/` moves to the new crate `crates/library-store`, with the lock of the home directory and without any other change of behaviour. The tests move along. The example `attach_library`, with which `tools/library-harness-check` works, uses the new crate and stays in `kleya-cli`, whose code reads the Library.
2. **The user** (step 1 of the request): `use`, `use --none` and `status` for this machine, with links, variables, originals and the exchange of files. Servers with a credential are left out with exit `1`. This is useful without the later pull requests: every skill and every server without a secret is there for all harnesses of the user.
3. **Projects** (step 2 of the request): `--project`, the places in a project, the ignore files, the search of the history, and the causes `tracked` and `hidden`.
4. **`kleya library run`,** for servers without a credential. The message that refuses a project in a Space or in a local copy names it from then on. Built. The review with real harnesses added one refusal that was not planned: that of a server which Codex or OpenCode would mix with another one of the same name.
5. **Credentials.** `start-server`, the question, and credentials in `run`.

Pull request 5 needs the digest of a server's definition and the list of servers in a consent. Both come with pull request 5 of [`node_library`](2026-12-26-node_library.md#order-of-work), which builds on its pull request 4. It does not need the store in the memory of `kleya-noded` from pull request 4. Until then, a Library with such servers can be used here for everything else.

### Code

References are to `feat/library-kiro` at `11ddbac`.

- **Store.** `LibraryStore::open`, `attach`, `detach` and `status` in `crates/node-daemon/src/library/mod.rs:49-208` already take a home and a state directory. What ties them to the daemon is `crate::{invalid, failure}`, `storage::private_dir`, and `RemoteMachine` in `attach` and `check_machine`. `private_dir` moves along. In place of `RemoteMachine`, the store gets what `node-core::library::machine` reads from it, and `check_machine` stays in `node-daemon`. `crates/node-daemon/src/library/` is now `crates/library-store/src/`, with `mod.rs` as `lib.rs`.
- **Lock.** `crates/node-daemon/src/session.rs:560-585` holds `machine.lock` around every use of the store. The home lock goes into `library-store`, on a descriptor of its own of the directory that `Tree::open` (`tree.rs:108`) opens, because it is taken before the store is opened. `with_machine_store` also serves `exec` and jobs, and calls `library::recover` for each of them. Requests about a Library take the home lock before `machine.lock`. The others only try it, without waiting, if there is a journal of a Library, and go on without the recovery if it is taken. A `kleya-noded` from before pull request 1 does not take it; `use` on such a machine is protected only by the second look before each rename.
- **Places.** `HarnessId::skills_directory`, `servers_file` and `directory_variables` (`crates/node-core/src/library/harness/mod.rs:135-172`) get a scope, user or project. The places stay pure data. `library-store` opens one `Tree` for each real directory, so that following a link once does not weaken the rule against links below it.
- **Shared skills.** `render` (`mod.rs`) always writes `.agents/skills`. It gets the scope and the harnesses of the set, and does so always only for a Node.
- **Skill directories.** Today the store looks at files only: a directory of the user with the name of a skill and without `SKILL.md` receives the files of the Library, and keeps them apart correctly at removal. The conflict `exists` for such a directory is new, and holds only for `use`, so that attached Nodes do not change.
- **Attributes.** `Tree::write` (`tree.rs:187`) replaces a file by a new one. On Linux, `fgetxattr` and `fsetxattr` of `rustix` copy the attributes. On macOS, `fclonefileat` makes a copy with attributes and access list, whose contents are then replaced.
- **Exchange.** `renameat_with` of `rustix` with `RenameFlags::EXCHANGE`, which is `RENAME_EXCHANGE` on Linux and `RENAME_SWAP` on macOS. The file that comes out is under the temporary name. It is removed only after it was compared with what was merged. `EINVAL`, `ENOSYS` and `ENOTSUP` lead to the rename of today. If the process ends between the exchange and the comparison, `recover` finds the file under the temporary name. It must compare it before `remove_leftover` deletes it. A small file beside the journal, `pending-exchange.json`, therefore has the path and the digests of the old and the new contents. The journal does not, because it is written before the merge, which can be repeated.
- **`.gitignore`.** A new one is written completely in the directory of the repository (`git rev-parse --absolute-git-dir`, or `.jj`), which neither Git nor `jj` looks at, and gets its name with `linkat`. An empty or half-written one can be recorded by a `jj` that runs at that moment, and then stays tracked. If the two are on different file systems, it is created with `O_EXCL` and one `write`, and the look at the end finds what went wrong. Lines are appended to an existing one with one `write` and removed through the temporary file, which the lines name.
- **Tracked paths.** `git ls-files` for the index, then `git --git-dir <store> rev-list --all --full-history -1 -- <paths>`. Without `--full-history`, Git leaves out a path that only a merged branch had. Only if that finds a commit, `git log` with `-m --name-only` says which paths they are, which takes longer. A path is `:(top,literal)<path>`, on macOS with `icase`. The store is what `git rev-parse --git-common-dir` or, without `.git`, `jj --ignore-working-copy git root` prints. Without that option, `jj` first records the working copy. `refs/jj/keep/` covers the commits that only `jj` keeps, also that of the working copy, for which `jj --ignore-working-copy file list` takes the place of the index. Every `git` runs with `-c core.fsmonitor=false`, because `ls-files` otherwise starts the program that the configuration of the repository names, with `GIT_NO_LAZY_FETCH=1`, `GIT_TERMINAL_PROMPT=0` and `GIT_OPTIONAL_LOCKS=0`, with `GIT_ALLOW_PROTOCOL` empty for Git before 2.44, and without every other variable of Git except those that name its settings and its own programs. `GIT_CEILING_DIRECTORIES` keeps it from taking the repository above for a damaged one. Both programs are started by their whole path, never from the repository, and in a process group of their own, so that Ctrl-C does not end the last look. `kleya-cli` runs the programs and passes the result to `library-store`.
- **Refusal in a Space.** `crates/kleya-cli/src/library/mounts.rs` finds mounted Spaces. A local copy is found by its `.kleya/copy-id`.
- **Status.** `crates/kleya-cli/src/library/status.rs` and `nodes.rs` ask Nodes only. The local part runs first and needs no bus. `BindingStore::open_existing` says whether a Node is paired and creates nothing, unlike `open_default`, which `Nodes::paired` uses.
- **Repository pages.** `AGENTS.md` (crate map, invariants), `ONBOARDING.md` and `CONTRIBUTING.md` say 15 crates and change to 16 with pull request 1. So do `.mutants.toml`, whose paths name `crates/node-daemon/src/library`, and the release check of crate versions. The six programs stay six.

### What was measured

On Linux (arm64) with Claude Code 2.1.358, Codex 0.180.0, OpenCode 1.19.6 and 2.6.7, Grok Build 1.0.116, Antigravity CLI 1.6.4, OMP 19.8.14, `jj` 0.48.0 and Git 2.50.1, in temporary home directories, without a login:

| Question | Result with the code of today |
|---|---|
| Change between two Libraries of 16 skills and 2 servers for all harnesses | 0.9 to 1.2 seconds with a debug build. Removal: under 0.1 seconds |
| Configuration files after removal | All values intact. Four of six differ in bytes: a last newline was added, or JSON on one line was spread |
| Attributes | Mode kept. Extended attribute lost, hard link cut |
| `~/.codex` or `config.toml` as a link | Refused, nothing changed |
| Full disk | Error, and the home directory is as before |
| Two stores with one home directory | The second is refused with `exists` |
| Files with the `.gitignore` files described above | Not in `git status` or `jj st` in any of the repository forms listed under testing. `git add` and `jj file track` refuse them. Claude Code, Codex, OpenCode 1 and 2, Grok and OMP still find what was checked in each: skills for Codex, servers for OpenCode 2 |
| `jj new` onto a commit that tracks a path of the set | `jj` shows the file of Kleya as modified |
| `git switch` to such a branch | The file is replaced by that of the branch, and is gone after switching back |
| Search for tracked paths in this repository (1,168 commits) | 0.26 seconds |
| `flock` on a directory | A second process is refused until the first closes it |
| `rev-list` for a path that only a merged and deleted branch had | Not found. Found with `--full-history` |
| `rev-list` in a clone with `--filter=tree:0` and `GIT_NO_LAZY_FETCH=1` | Ends with `128`. With `--filter=blob:none` it works |
| `git ls-files` with a program in `core.fsmonitor` | The program runs |
| `jj git root` in a changed working copy | Records an operation. With `--ignore-working-copy` it does not |
| `jj status` between the creation and the writing of a `.gitignore` | `jj` tracks the `.gitignore` from then on |
| `npx -y <name>@<version>` in a directory that has this version in `node_modules` | The program in the directory runs, without a request to the registry |
| Exchange of two files on XFS | Works |
| `kleya library run` with Claude Code, Codex and OpenCode 1 | Each starts the servers with the right values, and the first and the last find the skills. Each keeps the lock that it inherits after `kleya` was killed, and the lock is free when it has ended |
| A server of the same name in the user's own configuration, with `-c` in Codex and `OPENCODE_CONFIG_DIR` in OpenCode 1 | Merged field by field. The user's variables reach the server of the Library. With a `url` of the user beside a `command`, Codex does not start |
| The same in `~/.opencode/`, in the file of `OPENCODE_CONFIG`, and in a profile of Codex (`-p`) | Merged in the same way |
| The same in `OPENCODE_CONFIG_CONTENT` | The command of the user runs in place of that of the Library |
| Ctrl-Z in Claude Code 2.1.358 behind `kleya` | The shell gets the terminal back, as without `kleya` |
| A skill of the same name of the user or the project, with `OPENCODE_CONFIG_DIR` | That of the Library counts |

Project servers were started from the places in the table of projects for Claude Code, Codex, OpenCode 1 and 2, Grok and OMP, with a server of the same name in the user configuration. Claude Code needs another plugin name for the project than for the user, or the plugin of the user counts. Codex does not find the root of a `jj` repository without `.git`.

**Not measured.**

- Nothing was run on macOS: `fclonefileat`, access lists, `flock` on a directory, the Keychain at the start of a server.
- Kiro was not run. Antigravity started no project server without a login.
- With `PI_CODING_AGENT_DIR` set, OMP found the user's skills in the new directory, but its list did not show the user's servers there, although its source reads `mcp.json` in that directory. Until somebody has explained this, the variable is a conflict.
- That OMP starts the servers in the project files of Codex and OpenCode comes from its documentation and source.
- The precedence of equal skill names outside Claude Code and Codex, and `.agents/skills/` in OMP from a subdirectory, come from documentation. So does `.grok/skills/`.
- What a running harness notices comes from documentation.
- Grok's `--plugin-dir` needs a login to check, and OMP's did not start a server in the one session that was tried. `run` leaves both out.

### Sources for harness behaviour

Read on 2026-12-27.

- Claude Code: `code.claude.com/docs/en/` pages `mcp`, `skills`, `plugins/loading`, `worktrees`, `cli-reference`, `env-vars`
- Codex: `learn.chatgpt.com/docs/` pages `config-file/config-basic`, `config-file/config-advanced`, `config-file/config-reference`, `build-skills`, `extend/mcp`
- OpenCode 2: `opencode.ai/docs/` pages `config`, `skills`, `cli/commands`. OpenCode 1: `config/paths.ts`, `config/config.ts` and `skill/index.ts` in the source of version 1.19.6, for `OPENCODE_CONFIG_DIR` and the `.gitignore`
- Grok Build: `docs.grok.com/build/features/` pages `mcp-servers`, `skills-plugins-marketplaces`, `docs.grok.com/build/settings/reference`, and `docs.grok.com/build/agents-window/skills`, which compares the directories that each surface reads
- Antigravity: `antigravity.google/docs/` pages `customization-discovery`, `mcp`, `workspace-trust`
- Kiro: `kiro.dev/docs/` pages `mcp/configuration`, `skills`, `configuration`, `permissions`
- OMP: `mcp-config.md`, `skills.md` and `environment-variables.md` in the documentation of version 19.8.14, and `discovery/builtin.ts`, `discovery/codex.ts` and `discovery/opencode.ts` in its source
- `jj`: `docs.jj-vcs.dev/latest/working-copy`
- npm: `docs.npmjs.com/cli/v11/commands/npm-exec` and `docs.npmjs.com/cli/v11/configuring-npm/npmrc`

---

## Merge plan

1. Merge [`node_library`](2026-12-26-node_library.md) and [`library_harnesses`](../2026-12-27-library_harnesses.md) first, which create `06-library.md` and complete its harnesses. The anchor `#approval-in-advance` in the block for the credentials page comes with the approvals of [`node_agents`](../2026-12-26-node_agents.md), on which pull request 5 depends too.
2. Add `.specs/cli/specs/04-local-library.md` from its block, with the date of the merge.
3. Apply the other blocks. Pull requests before the merge apply the parts that they implement, as the pull requests of `node_library` do. Until `06-library.md` exists, the pages link to its block.
4. Fold both schema fragments in, and check every `$ref`.
5. Set the status here to `Merged`, move the file to `merged/`, and move its line in [`.specs/README.md`](../../README.md).

---

## Assumptions and open questions

**Assumptions**

- `feat/library-kiro` is in `main` before pull request 1 starts.
- Pull request 5 of `node_library` keeps the digest of a server's whole definition.

**Decisions**

- *A crate of its own for the store.* **`library-store`, used by `kleya` and `kleya-noded`.** `node-core` has to stay free of side effects, and `kleya` must not depend on a daemon. A second implementation would drift from the first in the rules that protect the user's files.
- *Move first.* **Pull request 1 changes no behaviour apart from the additional lock.** A review can then compare the moved code with the old one.
- *Credentials last.* **The first four pull requests refuse nothing but the servers concerned.** Skills and servers without a secret are useful at once.
- *One change spec for the user and for projects.* **Both use the same store, record and commands.** The state of the first step has to leave room for the second.

**Open questions**

The owner accepted every recommendation on 2026-12-28, and the blocks above follow them. The two questions about Grok and Antigravity CLI are checks that are still to be made.

- *Start a server with a secret outside the project?* It protects the secret from a cloned repository. A server that looks for the project in its directory instead of asking the harness then does not find it. **Recommendation:** yes. An option in `library.toml` that names the directory of the project can follow if a real server needs it.
- *Does Grok ask before it starts the servers of a project, and does it find `.grok/skills/` of a set?* The documentation names a question only for hooks. Pull request 3 left this open: the check works on a home directory only, and Grok was not on the machine and would have had to be installed. **Recommendation:** give `tools/library-harness-check` a mode for projects, run it with Grok on a throwaway Node, and correct the table.
- *Which server does Antigravity CLI use if user and project have one of the same name?* The documentation says it for skills and agents only. **Recommendation:** name it as untested in the Library guide until somebody has checked it with a login.
- *Files in the project, or only `kleya library run`?* With `jj`, a commit that is fetched later can still make a file of Kleya part of a change, and only `run` excludes that. But `run` serves two harnesses completely and one in part. **Recommendation:** files, with `run` beside them.
- *Follow links without an option?* It would save a step for everyone whose settings are in a repository. **Recommendation:** no. `--follow-links` is needed once for each set, and shows the operator which repository changes.
- *Set aside an item of the user that has the same name, and bring it back at `--none`?* **Recommendation:** no, refuse. An item that is set aside looks lost, and is lost if the state directory is deleted.
- *Keep a copy of configuration files that can hold secrets of the user?* Without it, `--none` keeps all values but not always the bytes. **Recommendation:** yes, with mode `0600` and only while the set is in use.
- *A permission for secrets without an end in time?* Approvals for Nodes end after hours. **Recommendation:** yes, until the set or the server changes. The programs run on the machine that has the secret anyway, and a question on every day would be answered without reading.
- *Install a Library without the servers that lack a credential, or refuse it?* **Recommendation:** install, name them, and exit `1`.
- *Write for harnesses that are not installed?* This creates directories such as `~/.grok` on a machine without Grok. **Recommendation:** yes, as on a Node, with `--harness` for those who do not want it.
- *Project sets in a mounted Space?* The files would name programs of one host and reach every other. **Recommendation:** refuse, and use `run` there.

# 04 — Library on This Machine

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** cli

**Read first:** [Library of Skills, MCP Servers and Plugins](../../nodes/specs/06-library.md) for the manifest, the adapters, ownership, conflicts and interrupted changes. They hold here too, except where this page says otherwise.

`kleya library use` installs a Library for the harnesses on the machine where it runs, for the whole user or for one project. It needs only `kleya` and the Library, and `git` for a project in a repository. It reads no cloud setting, asks for no login and starts no daemon. `kleya library run` starts a harness with a Library that only this one process has. A server that needs a secret gets it [when it starts](#credentials-for-mcp-servers), and no file has it.

---

## Commands

```text
kleya library use <LIBRARY> [--project[=DIR]] [--harness NAME]... [--follow-links]
                  [--dry-run] [--force] [--json]
kleya library use --none [--project[=DIR]] [--dry-run] [--force] [--json]
kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]
kleya library run <LIBRARY> [--without-skills] -- <HARNESS> [ARG]...
```

`<LIBRARY>` is a name or a path as for `kleya library check`, and is checked in the same way. A relative path is recorded as an absolute one. The Library must not lie in a mounted Space.

`--harness` limits the set to some harnesses of the Library. A harness that the Library leaves out is refused (`2`). The set always covers what the last `use` said: what an earlier one installed for other harnesses is removed. The shared directory `.agents/skills/` is written only if a harness of the set reads it.

A **set** is what one `use` installed. The user has at most one, and each project has at most one. A second `use` replaces the set of the same place, `use --none` removes it, and `use --none` without a set is a success. The set of a project is added to that of the user.

`use` prints one row for the outcome and one for each item that changes or is in conflict, like `attach`, with `this machine` or the root of the project in place of the handle. After a change, stderr says for each harness how a running one gets the new set, and what remains to be done.

## What `use` never does

- **Overwrite something of the user.** A skill, a server or a file of the same name that Kleya did not write is the conflict `exists`, also if it is equal and also with `--force`. A directory with the name of a skill of the Library is one too, even if it holds no `SKILL.md`, unless it has nothing but `__pycache__` directories, and in a project the `.gitignore` of Kleya. A conflict refuses the whole `use`, and the message names the item and `--harness`.
- **Act on a default.** `default_library` is for `kleya launch`. `use` always needs a name.
- **Approve something in a harness.** Where a harness asks whether it may start a server or call a tool, the operator answers.
- **Install a harness, a runtime or a server.** Only `run` starts a harness.
- **Touch a plugin manager or marketplace of a harness.** A plugin of the user called `kleya-library` or `kleya-project` is the conflict `exists`.

## State

| Path | Contents |
|---|---|
| `~/.config/kleya/in-use/user/` | Set of the user |
| `~/.config/kleya/in-use/projects/<id>/` | Set of a project. `<id>` is 16 random bytes as hex, made at the first `use` and kept until `use --none` |
| `~/.config/kleya/in-use/run/<id>/` | What `kleya library run` gives to a harness, with a record of its own if a server there gets a secret. It goes when no process uses it any more |

Each set of a user or a project has the ownership record, the journal and the stored contents, that of the user `originals/`, and one with a secret also `library/start/`, the empty directory in which its [server starts](#credentials-for-mcp-servers). The record also has the path from which the Library was read, the harnesses, and the real path of each directory and file of a harness that a link or variable leads to. For a project, `project.json` beside it has the real path, device, inode and time of creation. It is there before the first file is in the project, and goes last, so that a set which was stopped is found. `in-use/` has a `.gitignore` with `*`, because `~/.config` is a repository for some operators and `originals/` can hold secrets. Directories have mode `0700` and files `0600`, or `0700` for programs. The places are the same on Linux and macOS. `use --none` removes the state, and every directory that `use` created and that is empty then. `in-use/created.json` lists those above the state, so that the last set removes what the first one created.

**Lock.** A command that changes a set or reads one holds an exclusive `flock` on the home directory itself, and for a project also on its root, in this order. The search of a history comes before the locks, because it can take long. The lock leaves no file and ends with the process. A command waits up to `LIBRARY_LOCK_WAIT_SECONDS` and then exits `74` without a change. So does one on a file system without such locks. `status` takes no lock if there is no state, and creates nothing. `use` asks its question about secrets before it takes the lock, so nobody has to wait for the answer. `start-server` takes none, because the record is replaced in one step. For a run, it only looks whether somebody still has the lock of that run.

For a request about a Library, `kleya-noded` takes the lock of its home directory too, so a Node and an operator who share an account exclude each other.

**Interruption.** The next `use` or `status` of the same place completes a change that was stopped, or undoes it. SIGINT before the first write changes nothing. After it, the change is completed first. Both exit `130`. A failed write, such as on a full disk, leads back to the state before. If there is no room for that either, the journal and the originals stay, the command says so (`74`), and the next one goes on from there. If the record or the journal cannot be read, every command says where it is (`74`) and changes nothing, so that the originals stay.

## Bringing back what was there

Merging an entry into a file can change its layout, for example when a JSON object was on one line. A Node accepts that. Here, Kleya keeps more:

1. Before the first change of a configuration file that exists, `use` copies its bytes to `originals/`, and records the digest of what it writes.
2. If the file still has that digest at the next `use`, or is the original again, for example after a checkout of a repository, the new set is merged into the original. At `use --none`, the original bytes are written back.
3. If somebody else has changed the file since, the original is out of date and is deleted. Kleya then changes only its own entries, as on a Node. All values and comments of others stay, the layout can differ from the first one, and stderr says so.

An original can hold a secret that the user keeps in the configuration of a harness. It has mode `0600`, is never printed, and is deleted with the set.

The new file gets the mode, group, extended attributes and access list of the one that it replaces. A file with a second hard link is the conflict `path`, because a replacement would cut the link.

**A harness that writes at the same moment.** Kleya exchanges the new file with the old one in one step, and then looks at the file that it took out. If that is not the one that it had merged, a harness has written in between, and Kleya merges again from what that harness wrote, at most `LIBRARY_MERGE_ATTEMPTS_MAX` times in all. Then the last file of the harness is put back, and the command fails (`74`). On a file system that cannot exchange two files, Kleya looks right before the rename, as a Node does, and a write between the two is lost.

After the last write, `use` and `use --none` read every configuration file again, and merge again if a running harness has written back an old copy. If a harness does so after `use`, `status` reports `drifted`, and the same `use` with `--force` puts the entries back. If it does so after `use --none`, entries of Kleya are in the file again that lead nowhere, and the next `use` reports them as `exists`. stderr therefore advises ending the harnesses of the set before `use --none`.

`use --none` refuses to remove an item of Kleya that was edited, unless `--force` is given. It removes the data directories of plugins, which a change to another Library keeps. `--dry-run` names them.

## Links and moved directories

**Links.** Many operators keep `~/.claude`, `~/.codex` or `~/.agents` in a repository and link to it. A link on the way to an item is the conflict `path`, as on a Node, and the message shows where it leads. With `--follow-links`, Kleya resolves the links once, prints each real directory, and records it. Later commands use the record and need no option. The files then appear in that repository, and stderr says so. A target that belongs to another user, cannot be written, or lies in a mounted Space stays a conflict, and stderr does not offer the option for it. If two places lead to the same directory, for example `~/.claude/skills` to `~/.agents/skills`, each item is written and recorded once. If the home directory itself or a directory of a harness in it is a repository, stderr says that the files appear there, also without a link. A link outside the home directory that belongs to `root`, such as `/tmp` on macOS, is always followed.

Together with `--project`, `--follow-links` is refused (`2`), and any link below the root is a conflict. The links of a project come from its repository, and one of them could lead to any file of the operator.

**Variables.** `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME` and `XDG_CONFIG_HOME` (for `opencode`) move the directory of a harness. `use` follows the value in its own environment, prints it, and records it. An empty value counts as none. A value that is not an absolute path, and the variables of `omp` (`PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE` and `PI_PROFILE`), are the conflict `machine`. Project files do not depend on these variables.

If a variable or a link leads elsewhere at a later command, `status` reports `drifted` and names both directories. The next `use` removes the items from the recorded directory and installs them in the new one. For a link that leads elsewhere, it needs `--follow-links` again. `use --none` works on the recorded directory.

## A machine that is also a Node

`kleya-noded` can serve another operator, or the same one, under the same account. Its Library and the set of the user then meet in the same directories. Neither overwrites the other: an item with the same name is the conflict `exists` for the second one, and different names stand side by side. `use --none` never removes what a controller attached, and `detach` never removes what `use` installed.

For `claude-code`, both need the plugin directory `kleya-library`. If both Libraries have servers for it, the second one is refused, and `--harness` can leave `claude-code` out. If the machine settings of the Node manage the configuration file of a harness, that file has changed for `kleya-noded`, and `kleya node configure` is refused until `use --none`. Secrets [cannot be stored](../../11-credentials-and-sso.md) on a Node, so `use` leaves out the servers that need one there.

## Projects

The root of a project is the nearest directory at or above `DIR` and below the home directory that has `.jj` or `.git`, or else `DIR` itself. Outside of the home directory, the search ends at `/`. `DIR` is the current directory if it is not given, and always follows a `=`, so that the name of a Library is never taken for it. A Git worktree and a workspace of `jj` are projects of their own, so each can have its own set. The home directory, a directory above it, and `/` are refused. Directories are compared by device and inode, not by their names, which differ on macOS by case and by links such as `/tmp` and `/var`. A project in a mounted Space or in a [local copy](../../spaces/specs/08-local-copy.md) of one is refused too, because the files would reach other hosts that do not have what they refer to. So is one with a Space mounted at a place of the set, such as `.agents`. The message names `kleya library run`.

A directory has the set that was made for its path if it is the same directory, by inode and time of creation, or if one file of the set is there as Kleya wrote it. The second covers a backup that was put back. After a project was moved, `kleya` finds its set again if nothing is left at the recorded path, and the directory is the same and has every file of the set as Kleya wrote it. A new project at the old path gets a set of its own. A copy of a project has the files of Kleya but no set: they are the conflict `exists` there, and the message says that they can be deleted. `status --here` shows a set whose project is gone, and `use --none --project=DIR` with the old path removes its state.

### Files

| Harness | Skills | MCP servers | Asks for trust | Started in a subdirectory |
|---|---|---|---|---|
| `claude-code` | `.claude/skills/<name>/` | Plugin directory `.claude/skills/kleya-project/` | Yes, for the folder and for each server | Finds the skills, not the servers |
| `codex` | `.agents/skills/<name>/` | `.codex/config.toml` | Yes, for the folder | Finds both if the root has `.git` |
| `opencode` | `.agents/skills/<name>/` | `.opencode/opencode.json` | No | Finds both |
| `grok` | `.grok/skills/<name>/` | `.grok/config.toml` | Not known | Finds both if the root has `.git` |
| `omp` | `.agents/skills/<name>/` | `.omp/mcp.json` | No | Finds the skills, not the servers |
| `antigravity` | `.agents/skills/<name>/` | `.agents/mcp_config.json` | Yes, at its start | Finds both |
| `kiro` | `.kiro/skills/<name>/` | `.kiro/settings/mcp.json` | Yes, for the folder | Not known |

stderr names each harness that asks, and each that has to be started in the root. The rows of `antigravity` and `kiro` follow the documentation, because both do nothing before a login.

**Claude Code in a worktree.** A Git worktree without a `.claude/skills` directory shows the skills of the main checkout, so also those of its set. A set with `claude-code` in the worktree ends this. A session that the desktop app starts in a worktree reads project configuration from the main checkout. `use --project` in a worktree says so on stderr.

**OMP reads the files of others.** In its current directory, it also starts the servers in `.codex/config.toml` and `.opencode/opencode.json`, whether or not the Library names `omp`. If a server of the set is there and not in `.omp/mcp.json`, stderr says so. OMP runs a value of `env` or of a header that begins with `!` as a shell command. `use --project` therefore refuses such a literal (`2`) in a server that it would write for `codex` or `opencode` and not for `omp`.

### Never in a commit

The files of a set belong to one operator and one machine. Kleya keeps them out of the repository:

- **It only creates files.** A configuration file that exists in the project is the conflict `exists`, whoever wrote it, also under the other name that OpenCode allows. Merging would put a change into a file that the team shares. The one exception is a `.gitignore`, below.
- **It refuses what the repository knows.** Before it writes, Kleya looks for the directory of each skill and for every other path of the set in the index and in every commit that a branch, a tag, another reference or a working copy leads to, also those that `jj` keeps. A commit that only the reflog of Git still has is not looked at. One that was ever tracked, or on macOS one that differs only by case, is the conflict `tracked`. The search needs `git`, contacts no other host and runs no program that the repository names. If it does not end within `LIBRARY_HISTORY_SEARCH_SECONDS`, if there is no `git`, or if a partial clone lacks the directories of old commits, the `use` is refused. The search covers the nearest repository at or above the root, which can also be the home directory. If that is one of Git and of `jj` at once, both are asked. Without a repository, no search and no `git` is needed. A submodule or another repository on the way to a file of the set, such as one at `.agents`, is not searched, so the `use` is refused (`2`). A submodule that is not checked out, or a file or link in the index at the place of such a directory, is the conflict `tracked`.
- **Every file is ignored from the start.** The directory of each skill and of the plugin gets a `.gitignore` with `*`. Any other directory gets one that names the files of Kleya in it, its temporary file and itself, and nothing else, so that a file that the user adds there later is not hidden. The `.gitignore` is written before every other file, appears with all of its text at once, and is removed after them. A new directory appears together with its `.gitignore`, because `jj` looks for that file before it lists the directory. In a directory that was there before, `jj` can still record it if it looks at that moment. In the directory of a skill it stays if something that Kleya did not write is left there, such as the cache of a script, and stderr names the directory. A directory above it that was there before the `use` stays too. `.git/info/exclude`, the ignore file of the user and the `.gitignore` files of the team stay as they are.
- **It holds for `jj` as for Git.** `jj` reads the same `.gitignore` files, in every workspace, without a colocated Git repository and with any `snapshot.auto-track`.

OpenCode writes `node_modules`, `package.json` and lock files into `.opencode/`, and a `.gitignore` that hides them and itself, unless there is one. The `.gitignore` of Kleya in `.opencode/` therefore names them too, and stays after `use --none` if one of them exists. OpenCode also adds `"$schema"` to a configuration file without it, so Kleya writes that key itself. Otherwise the file would be `modified` after the first start. If a `.gitignore` that is not tracked and hides itself is there already, Kleya adds its lines between two comments, and takes them out again. Any other `.gitignore` in such a directory is the conflict `exists`.

After the last write, `use` looks at the index, or in `jj` at the commit of the working copy, once more. If another program has added a path of the set meanwhile, the change is undone, and the message says how to end the tracking (`74`). `jj` keeps what it has recorded, so `use` is refused as `tracked` until its old operations are abandoned and collected.

**What remains.** A commit that is fetched later, also one that a shallow clone does not have yet, can have a file at a path of Kleya. Git then replaces the ignored file without a word. `jj` keeps the file of Kleya and shows it as a change of the tracked one, so the next commit would contain it. If the commit has a `.gitignore` at a path of Kleya, the files that Kleya's own one hid appear in `git status`, and `git add --all` takes them along. `status` reports such a path as `tracked`, and the next `use` is refused. A file there that is no longer the one that Kleya wrote belongs to the repository: Kleya gives it up, and neither overwrites nor removes it, also with `--force`. Otherwise `use --none --project` removes the file, and stderr names it, because the next commit would delete that of the repository. `jj restore` brings that one back. `status` looks only at the index or at the commit of the working copy, not at the history. `git add --force` also adds an ignored file, and a program that packs a directory without asking Git, such as `docker build`, takes the files along. No file of Kleya holds a secret. Whoever needs a guarantee uses [`kleya library run`](#starting-a-harness-without-files).

`git clean -x` deletes ignored files. `status` then reports `drifted`, and `use` with `--force` puts them back.

### The same name twice

| Situation | Result |
|---|---|
| A server of the project has the name of a server of the user | That of the project counts in `codex`, `opencode`, `grok` and `omp`, and by its documentation in `kiro`. For `antigravity` it is not known. Claude Code loads both, because each belongs to its plugin |
| A skill of the project has the name of a skill of the user with other contents, and the set covers `claude-code` | Conflict `hidden`: Claude Code would use the one of the user. It is not looked for if `~/.claude/skills` leads into a mounted Space |
| The same in another harness | Allowed. Codex and OMP offer both. In `opencode`, `antigravity` and `kiro`, that of the project counts. For `grok` it is not known |
| Another project file that a harness of the set reads has a server of the same name, such as `opencode.json` in the root, `.mcp.json` for `grok`, or one of the files of other harnesses that `omp` reads | Conflict `exists`. A file that cannot be read is a conflict with its cause |

The plugin directory of a project is called `kleya-project`. A Library with a skill of that name is refused for a project (`2`).

A skill that is added to the user later can hide one of a project. `status` in the project reports it as `hidden`.

## Starting a harness without files

`kleya library run <LIBRARY> -- <HARNESS> [ARG]...` starts a harness in the current directory with the Library, for this one process. It writes nothing into the project or the configuration of the harness, and needs no repository, so it also fits where a file of the team is in the way, and in a Space. The set is added to those of the user and the project.

| Program | How it gets the Library | Skills |
|---|---|---|
| `claude` | `--plugin-dir` | Yes, as `kleya-library-run:<name>` |
| `opencode` 1 | `OPENCODE_CONFIG_DIR`. Refused if it is set already | Yes. One of the same name of the user or the project does not count |
| `codex` | `-c mcp_servers.<name>=…` | No |
| `opencode` 2, `grok`, `omp`, `agy`, `kiro-cli` | Refused (`2`) | |

**Which harness.** `<HARNESS>` is the name of a program on the `PATH` or its path, and its file name says which harness it is. A relative directory on the `PATH` is skipped, because what it has depends on the project. A harness that is not found, that the Library does not name, or that would get nothing from it, is refused (`2`). `opencode --version` says which version it is. It runs in the current directory, for at most `LIBRARY_HARNESS_VERSION_SECONDS`. Any answer but a version 1 is refused (`2`). OpenCode 2 runs the servers in one background service for all projects, so a set for one process is not possible there. Each other program is added when a check has shown that it reads servers and skills from outside the project.

**What it gets.** The arguments of Kleya stand before those of the operator. For `codex`, the definitions of the servers are arguments, which other users of the machine can see in the process list. They hold no secret. A Library with skills is refused for `codex`, unless `--without-skills` says that this is intended. The option leaves the skills out for the others too. A server whose [secret](#credentials-for-mcp-servers) has no source or cannot go to this harness is left out, and stderr names it with the reason, as it does a server whose program is missing. The harness starts all the same.

**The same name twice.** Codex and OpenCode merge two servers of one name field by field. The variables of the other one would then reach the server of the Library, or Codex would not start. `run` therefore reads the configuration files of the user, those of the project from the current directory up to `/`, `~/.opencode/`, `/etc/codex/config.toml`, the file in `OPENCODE_CONFIG`, and that of a profile in the arguments for Codex (`-p`, `--profile`). If a server there has the name of one in the Library and a field that this one does not replace, `run` is refused (`2`). So it is if such a file cannot be read. A server without such a field gives way to that of the Library. The settings in `OPENCODE_CONFIG_CONTENT` count more than those of the Library, so a server of the same name there is always refused. Settings that an organisation manages are not looked at. Claude Code keeps both, because each belongs to its plugin.

**While it runs.** `kleya` stays beside the harness, reserves stdout for it and returns its status, or `128 + signal`. It passes on SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1 and SIGUSR2. A terminal sends Ctrl-C and Ctrl-\\ to the harness itself, so `kleya` does not send these two a second time. On Linux, a signal that `kleya` ignores from its start, as after `nohup`, is ignored by the harness too, except SIGINT. If the harness stops only itself while it has the terminal, `kleya` stops too, so that the shell gets the terminal back, and `fg` continues both. SIGINT before the start starts nothing (`130`).

**What is left.** The directory of a run has a lock of its own, which `kleya`, the harness and all that the harness starts inherit. So it stays as long as one of these processes runs, also if `kleya` was killed. When the harness has ended, `kleya` removes the directory if nobody uses it any more. Otherwise the next `run`, or the next `use` that is no dry run, does. A failure to remove it is only a warning. The home directory is locked while the files are written or removed, and not while the harness runs. On a file system without locks, `run` is refused (`74`).

## Credentials for MCP servers

A server of the Library can name a [stored secret](../../11-credentials-and-sso.md). Files hold no secret here either.

**A program that the harness starts.** Its entry starts `kleya library start-server <SET> <SERVER>` in place of the command, and has no variables. `<SET>` is `user`, or the `<id>` of a project or of a run: 32 hexadecimal digits in lower case. `start-server` takes the command, arguments, variables and directory from the stored contents of the set, not from the entry. It checks every byte of these contents against the record, and the server and the names of its secrets against the permission there. Then it reads the secret, as at every start, sets it as the variable that the server's `env` names, for this process only, and replaces itself with the command. Neither the harness nor its other servers get a stored secret into their environment.

`start-server` writes nothing to stdout, which belongs to the server, never asks, and needs neither the configuration of Kleya nor a login. It forbids core dumps before it reads a secret, and removes every variable `KLEYA_MCP_…` that it was given. If something is missing or does not agree, or the Keychain would have to ask, it ends with a message on stderr, and the harness shows a server that did not start.

The entry names `kleya` by the absolute path under which the `PATH` has it, without resolving links, so that an update keeps it valid and a harness that a desktop starts finds it. Entries of the `PATH` that are relative or end in `node_modules/.bin` are skipped, because whoever has the project could replace the program there later. If the `kleya` on the `PATH` is another file than the one that runs, or none is there, it is the path of the one that runs. The record keeps it. If nothing is there any more, `status` lists the server under `missing_commands`.

**Its directory.** A server that gets a secret and has no `cwd` starts in the empty private directory of its set, not in that of the harness. In a project, the files of the repository would otherwise decide what gets the secret: `npx` runs a package from `node_modules` there if name and version match, and an `.npmrc` there can name another registry. This also holds in a folder that the operator has not trusted, because a server of the user starts there too. A server learns the project from the harness, through the roots of MCP. stderr names each server to which this applies. A server of a plugin starts in the root of the plugin, as always. That is a part of the stored contents, which are checked.

**Its `PATH` and the variables of npm.** An empty directory is not enough if `npx` or a script of `npm` has started the harness itself. The environment then has the registry and the directories of that project. `start-server` therefore

- leaves out every entry of the `PATH` that is relative or ends in `node_modules/.bin`, both to find the program and in what the program gets,
- removes `INIT_CWD`, `NODE_OPTIONS`, `NODE_PATH`, `EDITOR` and every variable that begins with `npm_`, if `npm_command` or `npm_lifecycle_event` shows that npm has set them. A line `node-options` in the `.npmrc` of a project becomes `NODE_OPTIONS`, which can run code in the server,
- starts the program by its absolute path, and sets `PWD` to its directory.

A registry or `NODE_OPTIONS` that the operator has set in the environment of the shell still counts, except behind `npx`. `~/.npmrc` always counts.

**The question.** `use` asks once for all secrets, before it changes anything:

```text
These programs on this machine can read and keep these secrets whenever a harness starts them, and each works until its issuer ends it:
  docs    9c04e7a15d2b8f36  for docs (npx -y @example/docs-mcp@2.1.0)
  deploy  51be07d3c9a8f264  for deployment-api (./bin/deployment-api)
Allow this for user library 'team' until it is changed or removed? [y/N]
```

A refusal, or a missing terminal, changes nothing and exits `10`. A dry run asks nothing, and neither does a `use` that is refused for another reason. After a yes, `kleya` reads each value once, so that macOS can ask for the Keychain here and not at the start of a server.

The permission belongs to one set. It has the names of the secrets and the same digest of the server's whole definition as [an approval](../../nodes/specs/06-library.md#credentials-for-mcp-servers), so `use` asks again only for a server that is new or was changed. If another command changes the set while the question waits, so that a server would get a secret nobody was asked about, `use` changes nothing (`74`). A new value under the same name needs no question. `kleya creds remove` ends the use of the secret at the next start. A server that runs keeps the value.

**What gets no secret from `use`.** A header of an HTTP server, because the harness itself would have to hold the value, and a value that is issued anew, because it needs a person at each start: a preset such as `github` or `aws`, and any other name for which [another source comes before the stored secret](../../11-credentials-and-sso.md). `start-server` never asks such a source. `use` leaves these servers out, and also one whose secret is not stored. It names each with the reason, lists their variables in `credentials_needed`, and exits `1`. Everything else is installed.

**What `run` gives.** `run` asks each time, because its permission ends with the harness:

| Harness | Stored secret for a program | Value that is issued anew, for a program | Header |
|---|---|---|---|
| `claude`, `opencode` 1 | Through `start-server`, as above | The harness gets it in the variable that a [Node](../../nodes/specs/06-library.md#credentials-for-mcp-servers) uses. `start-server` gives it to the server under its own name | The harness gets it in such a variable |
| `codex` | Through `start-server`, as above | The server is left out | The server is left out |

The permission of a run ends with [its last process](#starting-a-harness-without-files). `start-server` looks at the lock of the run, so it refuses also if `kleya` was killed and the files are still there.

What the harness holds, its other servers and tools can read too, and the question says that it is sent to the harness. Before the questions about such values, stderr names what the line of a server does not show, such as its other variables and headers. A run that would be refused anyway asks nothing. If a question is declined, or there is no terminal for it, no program is started (`10`).

**What this protects against.** A secret does not get into a file of a harness, an argument, a log or a repository, and a changed entry does not get it without a question. It is no protection from other programs of the same user. They can start the server, change the ownership record, or on Linux read the stored secret itself. So can every program that a repository makes a harness start. A server without a secret starts in the directory of the harness, and what is said above about `npx` holds for it as for every server that an operator enters by hand.

## Changing the set while a harness runs

A server that runs is not stopped. The stored contents of the set before are kept until the next change, so its files stay. stderr gives this advice for each harness of the set:

| Harness | Skills | MCP servers |
|---|---|---|
| `claude-code` | At once | `/reload-plugins` |
| `codex` | At once | Restart |
| `opencode` | Restart | Restart. For version 2, `opencode service restart` |
| `grok` | Restart | `/mcps`, then `r` |
| `antigravity` | Restart | Open `/mcp`, which reads the configuration again |
| `kiro` | Restart | At once, by itself |
| `omp` | Restart | `/mcp reload` |

The table follows the documentation of the harnesses. Restart stands where it says nothing, and is right for all of them.

## Status

`kleya library status` prints this machine first, then the project of the current directory if it has a set, then the paired Nodes. `--here` leaves the Nodes out and lists the sets of all projects, by their paths. With `--node`, only the named Nodes are shown. `--here` together with `--node` is refused (`2`). If no Node is paired, or with `--here`, `kleyad` is not started.

The [states](../../nodes/specs/06-library.md#status-and-drift) are those of a Node. The digest is compared with the Library that is named, or else with the one at the recorded path. If that cannot be read, the state is `unknown`. If the set cannot be read, for example because another command has the lock, it is `unreachable`, with the reason. A path that is `tracked` or `hidden` makes a project `drifted`. A project without its directory is `unreachable`, and so is one in a Space that was mounted there later. `none` for this machine counts as a problem for the exit code only with `--here`.

For each server with a permission, `status` tries whether its secret can still be read. If not, the variable is in `credentials_needed`, and stderr says that the server cannot start, and why. After an update of `kleya`, macOS can ask for the Keychain again. On a terminal, `status` lets it ask, and otherwise reports it.

## Compared with a Node

| | Node | This machine |
|---|---|---|
| Digest, adapters, ownership, journal | Same | Same |
| `--dry-run`, `--json`, exit codes | Same | Same, and `10` for a refused question |
| `--force` | Only for what Kleya wrote | Same |
| Links, moved directories | Refused | Followed with `--follow-links`, or as the variables say |
| Bytes of a configuration file after removal | Layout can differ | As before, if nobody else changed the file |
| A write of a harness between the last look and the rename | Lost | Kept, where the file system can exchange two files |
| Credentials | In memory of `kleya-noded`, until an end | Read at each start, as long as the set is in use |
| Projects | No | Yes |
| `default_library` | At a launch | No effect |

## Outside the scope

- Hooks, commands, subagents, rules and every other setting of a harness.
- Fetching a Library from Git or a registry.
- Installing or updating harnesses, runtimes and servers.
- Configuration of `root`, of a managed device or of an organisation, which can overrule a Library.
- Answers to questions of a harness about trust and tools.
- Project sets on Nodes, more than one set in one place, and Windows outside WSL.
- Choosing a set by a file in the project, or on entering a directory.

## Check with real harnesses

[`tools/library-harness-check/credentials.py`](../../../tools/library-harness-check/README.md) checks the secrets on this machine with real harnesses, in a home directory of its own and without a login. Results of 2026-12-30, on Linux arm64:

| Harness | User set | Project set | `run`, program | `run`, header |
|---|---|---|---|---|
| Claude Code 2.1.358 | The server gets the secret | The server gets the secret | The server gets the secret | The server gets the secret |
| Codex 0.180.0 | The server gets the secret | The server gets the secret | The server gets the secret | Left out, as intended |
| OpenCode 1.19.6 | The server gets the secret | The server gets the secret | The server gets the secret | The server gets the secret |

Each program ran in the empty directory, and the one of the same name in the project was not started. The secret was in no argument of a process, and in no file but the store of secrets and what the test server wrote itself. Nothing of this was run on macOS.

## Limits

The [limits of a Library](../../nodes/specs/06-library.md#limits) hold, and these in addition:

| Constant | Value | Purpose |
|---|---|---|
| `LIBRARY_LOCK_WAIT_SECONDS` | `5` | Longest wait for another command that changes a set. Below the `10` seconds that `status` gives a Node, so that the Node can still say why it did not answer |
| `LIBRARY_LOCK_RETRY_MILLISECONDS` | `20` | Time between two attempts to get the lock |
| `LIBRARY_HISTORY_SEARCH_SECONDS` | `60` | Longest search of a repository for tracked paths |
| `LIBRARY_HISTORY_ANSWER_BYTES_MAX` | `67_108_864` | What `git` or `jj` may answer to one question of this search. A `use` is refused beyond it |
| `LIBRARY_GITIGNORE_BYTES_MAX` | `65_536` | Existing `.gitignore` to which Kleya adds lines |
| `LIBRARY_HARNESS_VERSION_SECONDS` | `10` | Longest wait for `opencode --version` |
| `LIBRARY_HARNESS_VERSION_BYTES_MAX` | `4_096` | What is read of its answer |
| `LIBRARY_PROJECTS_MAX` | `256` | Projects with a set. One more is refused (`2`), and the message names `status --here` |

Compile-time assertions: `LIBRARY_LOCK_WAIT_SECONDS < LIBRARY_STATUS_TIMEOUT_SECONDS`, `LIBRARY_LOCK_RETRY_MILLISECONDS < LIBRARY_LOCK_WAIT_SECONDS * 1_000` and `LIBRARY_GITIGNORE_BYTES_MAX < LIBRARY_CONFIG_BYTES_MAX`.

---

## Assumptions and open questions

**Assumptions**

- The file system of the home directory and of the project has an atomic rename.
- A harness reads the same places on macOS as on Linux.

**Decisions**

- *Originals.* **A copy of the bytes, used only while the file is as Kleya left it.** Restoring it in any other case would undo a change of the user.
- *Follow variables, but not links.* **A variable is a setting of the harness, a link can lead anywhere.** With the option, the operator sees the target once.
- *Leave out a server without its secret.* **Install the rest and exit `1`.** A Node also takes a Library whose credentials are missing.
- *All harnesses by default.* **Also those that are not installed.** As on a Node, one that is installed later finds the Library.
- *`use`, not `attach --here`.* **A verb of its own.** `attach` names Nodes and contacts them, and a missing `--node` must not change this machine.
- *Files in the project.* **Written there and hidden, not only given at the start.** Most harnesses are started without `kleya`, also by an editor.
- *An ignore file beside each file.* **Not `.git/info/exclude`.** That file belongs to the user, is shared by all worktrees of a repository, and lies in different places for a worktree and for a workspace of `jj`.
- *No merge into a project file.* **Conflict instead.** A change in a tracked file is what the operator must never commit by accident.
- *Never follow a link of a project.* **`--follow-links` is for the user only.** A repository could otherwise choose which file of the operator Kleya writes.
- *A server with a secret starts outside the project.* **An empty directory, unless `cwd` names one.** A repository that was only cloned could otherwise put its own program in the place of a pinned package and get the secret.
- *A secret at each start.* **Not in the environment of the harness.** The harness is started without `kleya`, and this way only the one server gets the value.
- *A permission without an end in time.* **It holds until the set or the server changes.** The programs run on the machine that has the secret anyway, and a question on every day would be answered without reading.
- *A random name for the set of a project.* **Not a digest of its path.** A moved project keeps it, and a new project at the old path must not meet it.
- *Refuse a server that a harness would mix.* **Not rename it.** The name is part of what the model sees, and the operator knows which of the two they want.
- *A lock that the harness inherits.* **Not the process ID of `kleya`.** `kleya` can be killed while the harness goes on, and an ID can be used again.
- *Trust stays with the operator.* **Kleya does not write a trust setting.** A harness asks because a folder can hold servers of somebody else, and these would be trusted too.

**Open questions**

- *Does Grok ask before it starts the servers of a project, and does it find `.grok/skills/` of a set?* Its documentation names a question only for hooks. Nobody has tried it yet.
- *Which server does Antigravity CLI use if user and project have one of the same name?* Its documentation says it for skills and agents only.

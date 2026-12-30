# 04 — Library on This Machine

**Status:** Draft · **Date:** 2026-12-29 · **Owner:** Ant Stanley · **Scope:** cli

**Read first:** the [Library block](../../changes/2026-12-26-node_library.md#specsnodesspecs06-librarymd-add-new-page) for the manifest, the adapters, ownership, conflicts and interrupted changes. They hold here too, except where this page says otherwise.

`kleya library use` installs a Library for the harnesses on the machine where it runs, for the whole user. It needs only `kleya` and the Library. It reads no cloud setting, asks for no login and starts no daemon. Sets for one project, `kleya library run` and credentials for servers on this machine are [accepted](../../changes/2026-12-27-library_use.md) and not built yet.

---

## Commands

```text
kleya library use <LIBRARY> [--harness NAME]... [--follow-links] [--dry-run] [--force] [--json]
kleya library use --none [--dry-run] [--force] [--json]
kleya library status [<LIBRARY>] [--here] [--node HANDLE...] [--json]
```

`<LIBRARY>` is a name or a path as for `kleya library check`, and is checked in the same way. A relative path is recorded as an absolute one. The Library must not lie in a mounted Space.

`--harness` limits the set to some harnesses of the Library. A harness that the Library leaves out is refused (`2`). The set always covers what the last `use` said: what an earlier one installed for other harnesses is removed. The shared directory `.agents/skills/` is written only if a harness of the set reads it.

A **set** is what one `use` installed. The user has at most one. A second `use` replaces it, `use --none` removes it, and `use --none` without a set is a success.

`use` prints one row for the outcome and one for each item that changes or is in conflict, like `attach`, with `this machine` in place of the handle. After a change, stderr says for each harness how a running one gets the new set, and what remains to be done.

## What `use` never does

- **Overwrite something of the user.** A skill, a server or a file of the same name that Kleya did not write is the conflict `exists`, also if it is equal and also with `--force`. A directory with the name of a skill of the Library is one too, even if it holds no `SKILL.md`, unless it has nothing but `__pycache__` directories. A conflict refuses the whole `use`, and the message names the item and `--harness`.
- **Act on a default.** `default_library` is for `kleya launch`. `use` always needs a name.
- **Approve something in a harness.** Where a harness asks whether it may start a server or call a tool, the operator answers.
- **Install a harness, a runtime or a server,** or start one.
- **Touch a plugin manager or marketplace of a harness.** A plugin of the user called `kleya-library` is the conflict `exists`.

## State

The set is in `~/.config/kleya/in-use/user/`: the ownership record, the journal, the stored contents, and `originals/`. The record also has the path from which the Library was read, the harnesses, and the real path of each directory and file of a harness that a link or variable leads to. `in-use/` has a `.gitignore` with `*`, because `~/.config` is a repository for some operators and `originals/` can hold secrets. Directories have mode `0700` and files `0600`, or `0700` for programs. The places are the same on Linux and macOS. `use --none` removes the state, and every directory that `use` created and that is empty then.

**Lock.** A command that changes a set or reads one holds an exclusive `flock` on the home directory itself. The lock leaves no file and ends with the process. A command waits up to `LIBRARY_LOCK_WAIT_SECONDS` and then exits `74` without a change. So does one on a file system without such locks. `status` takes no lock if there is no state, and creates nothing.

For a request about a Library, `kleya-noded` takes the lock of its home directory too, so a Node and an operator who share an account exclude each other.

**Interruption.** The next `use` or `status` completes a change that was stopped, or undoes it. SIGINT before the first write changes nothing. After it, the change is completed first. Both exit `130`. A failed write, such as on a full disk, leads back to the state before. If there is no room for that either, the journal and the originals stay, the command says so (`74`), and the next one goes on from there. If the record or the journal cannot be read, every command says where it is (`74`) and changes nothing, so that the originals stay.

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

**Variables.** `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `KIRO_HOME` and `XDG_CONFIG_HOME` (for `opencode`) move the directory of a harness. `use` follows the value in its own environment, prints it, and records it. An empty value counts as none. A value that is not an absolute path, and the variables of `omp` (`PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE` and `PI_PROFILE`), are the conflict `machine`.

If a variable or a link leads elsewhere at a later command, `status` reports `drifted` and names both directories. The next `use` removes the items from the recorded directory and installs them in the new one. For a link that leads elsewhere, it needs `--follow-links` again. `use --none` works on the recorded directory.

## A machine that is also a Node

`kleya-noded` can serve another operator, or the same one, under the same account. Its Library and the set of the user then meet in the same directories. Neither overwrites the other: an item with the same name is the conflict `exists` for the second one, and different names stand side by side. `use --none` never removes what a controller attached, and `detach` never removes what `use` installed.

For `claude-code`, both need the plugin directory `kleya-library`. If both Libraries have servers for it, the second one is refused, and `--harness` can leave `claude-code` out. If the machine settings of the Node manage the configuration file of a harness, that file has changed for `kleya-noded`, and `kleya node configure` is refused until `use --none`.

## Credentials

A server that needs a credential is left out, because `kleya` cannot give it one here yet. `use` installs the rest, names the server on stderr and its variables in the rows `missing-credential`, and exits `1`.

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

`kleya library status` prints this machine first, then the paired Nodes. `--here` leaves the Nodes out. With `--node`, only the named Nodes are shown. `--here` together with `--node` is refused (`2`). If no Node is paired, or with `--here`, `kleyad` is not started.

The states are those of a Node. The digest is compared with the Library that is named, or else with the one at the recorded path. If that cannot be read, the state is `unknown`. If the set cannot be read, for example because another command has the lock, it is `unreachable`, with the reason. `none` for this machine counts as a problem for the exit code only with `--here`.

## Limits

The limits of a Library hold, and these in addition:

| Constant | Value | Purpose |
|---|---|---|
| `LIBRARY_LOCK_WAIT_SECONDS` | `5` | Longest wait for another command that changes a set. Below the `10` seconds that `status` gives a Node, so that the Node can still say why it did not answer |
| `LIBRARY_LOCK_RETRY_MILLISECONDS` | `20` | Time between two attempts to get the lock |

---

## Assumptions and open questions

**Assumptions**

- The file system of the home directory has an atomic rename.
- A harness reads the same places on macOS as on Linux.

**Decisions**

- *Originals.* **A copy of the bytes, used only while the file is as Kleya left it.** Restoring it in any other case would undo a change of the user.
- *Follow variables, but not links.* **A variable is a setting of the harness, a link can lead anywhere.** With the option, the operator sees the target once.
- *Leave out a server without its secret.* **Install the rest and exit `1`.** A Node also takes a Library whose credentials are missing.
- *All harnesses by default.* **Also those that are not installed.** As on a Node, one that is installed later finds the Library.
- *`use`, not `attach --here`.* **A verb of its own.** `attach` names Nodes and contacts them, and a missing `--node` must not change this machine.

**Open questions**

- (None at this stage.)

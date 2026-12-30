# Change: Say how to begin in an empty workspace, and make its worktree

**Status:** Merged · **Merged:** 2026-12-29 · **Date:** 2026-12-29 · **Owner:** Kleya maintainers · **Target:** spaces, cli

A new workspace is an empty directory, and nothing says that it needs a Git worktree first. Every command that attaches a workspace will say so in one line, with the command that helps. `kleya space ws attach <name> <ws> --from <revision>` will make the worktree, with `jj` in it if the Space was made for `jj`. `kleya space status` will warn about a workspace that has a repository of its own.

---

## Motivation

After `kleya launch --space work --ws agent-1`, `git status` in `ws/agent-1` says `not a git repository`. Who then runs `jj git init --colocate` there, as every guide to `jj` says, gets a new repository in the workspace. It works, and no other host ever shows its commits. In `repo/`, the same command fails with `The target repo already exists`, because a mount has empty directories in `repo/.jj/repo/` for what other hosts have.

[`space_repository`](../2026-12-26-space_repository.md) answers this with `import` and `ws attach --branch`. It is accepted and not built. This change is the smaller part of it that a newcomer needs first, and leaves the rest as it is there.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md) | New section "Beginning in a workspace"; Decisions |
| [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | `--from`, the hint, the warning, the request `checkouts` |
| [`spaces/specs/canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | `checkouts` as request and answer, `WorkspaceCheckout` |
| [`08-testing.md`](../../08-testing.md) | Regression coverage |
| [`space_repository`](../2026-12-26-space_repository.md) (accepted, not built) | `--from` without `--branch` is no usage error; the hint for an empty workspace is there already |

User documentation: [`docs/spaces.md`](../../../docs/spaces.md) with a section "Begin with `jj`", [`docs/cli-reference.md`](../../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) and the [skill](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Git (`git worktree`) mechanics (Add)

A new section after this one:

> ## Beginning in a workspace
>
> A new workspace is an empty directory. A program finds the repository of the Space in it only once it is a Git worktree. `jj` then works on the same Git repository:
>
> | `vcs` | What makes the checkout of `<revision>`, in `repo/` | Then, in `ws/<ws>/` |
> |---|---|---|
> | `git` | `git worktree add -b <ws> ../ws/<ws> <revision>`: a new branch with the name of the workspace. If that branch exists and is at `<revision>`, `git worktree add ../ws/<ws> <ws>` | — |
> | `jj`, `both` | `git worktree add --detach ../ws/<ws> <revision>`. No branch is checked out, because a branch that is does not follow other hosts | `jj git init --colocate` |
>
> In a Space without a commit there is no revision. A new project begins with `git worktree add --orphan -b main ../ws/<ws>`, and with `jj git init --colocate` after it.
>
> **`jj` has a repository of its own in the workspace**, `ws/<ws>/.jj/repo/`, whose Git repository is that of the Space. Its commits and bookmarks are commits and branches in `repo/.git/`, and reach other hosts [like these](#contributions). Its operations are files of the workspace, and move with it.
>
> **A repository of its own**, on the other hand, is any other one at the top of a workspace: a directory `.git`, a file `.git` that names no worktree in `repo/.git/worktrees/`, or a `jj` repository whose Git repository is neither that of the Space nor the one that `.git` names. Its commits are only files of the workspace: no other host shows them. `kleya` changes nothing about it, and `kleya space status` says so. One in a directory further down is not looked for, because a test or a tool can make many of them.
>
> **`jj git init` in `repo/`** fails with `The target repo already exists`. That is intended: a checkout there would have no place for its files, since [nothing can be created in `repo/`](#directory-layout-and-slice-routing).

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
> ```

Becomes:

> ```text
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover] [--from <revision>]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `artifact list`:

> **An empty workspace is named, with the command that helps.** After `mount --ws`, `ws attach`, `attach --node`, `launch --space` and `node harness --space`, `kleya` asks the daemon with `checkouts`. If the workspace has no file, stderr gets one line. It says what is missing, the command of `kleya`, and in the directory where the Space is mounted the commands [by hand](02-namespace-and-vcs.md#beginning-in-a-workspace):
>
> | The repository has | The line |
> |---|---|
> | The branch that `HEAD` names | `workspace 'agent-1' is empty: git and jj find no repository in it yet. To check out 'main' there, run: kleya space ws attach work agent-1 --from main (by hand: cd <mountpoint>/repo && git worktree add --detach ../ws/agent-1 main && cd ../ws/agent-1 && jj git init --colocate)` |
> | Other refs only | The same with `<REVISION>`, and `a revision` in place of `'main'` |
> | No ref | `workspace 'agent-1' is empty, and so is the repository of the Space. To begin a project there, run: cd <mountpoint>/repo && git worktree add --orphan -b main ../ws/agent-1 && cd ../ws/agent-1 && jj git init --colocate` |
> | Not been read from the bucket since the attach, and the branch that `HEAD` names is not there | The second line without the commands by hand, because they would not wait |
>
> For a Node, the line begins with `on node 'dev', `, and its command with `kleya node exec dev -- `. It has the commands by hand only if there is no other, as `kleya node exec dev -- sh -c '<commands>'`. A Space made for `git` gets the commands without `jj`. stdout and the exit code stay as they are, also if the daemon does not answer or is too old to know the request. A [local copy](#local-copies) gets no such line.
>
> **`ws attach NAME WS --from REVISION`** also makes the checkout, with the `git` and `jj` of the user who runs `kleya`, and with their settings:
>
> 1. It attaches the workspace. One that this host holds already stays as it is.
> 2. The workspace must be empty. If the revision is not there and the shared slices were not read since the attach, it waits for them, for at most `SHARED_READ_WAIT_SECONDS` (60).
> 3. `jj` must be 0.48.0 or newer (`JJ_CHECKOUT_VERSION`), if the Space was made for it. An older one was not tested beside a Git worktree.
> 4. It runs the commands of the table, with the commit that `REVISION` names. A new branch is made by a `git branch` before them. With `jj`, it then makes the [managed setting](02-namespace-and-vcs.md#jujutsu-jj-workspace-mechanics) of `jj`, because the daemon does so only at its next look.
>
> stdout gets `checked out 'main' in workspace 'agent-1', at 8d481df2c1a0`, or for a new branch `checked out the new branch 'agent-1' in workspace 'agent-1', at 8d481df2c1a0`. If a step fails, or an interrupt ends it, what it has made is removed again: the files of the commit, `.jj`, the worktree, and the new branch if it is still at that commit. The workspace stays attached and is empty. Anything else that appeared in it meanwhile is not touched, and stderr says that it is there: `workspace 'agent-1' has files that the checkout did not make, and they stay there`. If Git has made no worktree, no file is removed.
>
> | Failure | Exit |
> |---|---|
> | `REVISION` is empty, begins with `-` or names no commit, the Space is a local copy or not mounted here, the workspace has files, or with `git` a branch with its name is at another commit or checked out elsewhere | `2` |
> | `git` or `jj` is missing, too old or fails, or the shared slices could not be read in time and lack the revision. The message has the error that the program printed | `74` |
> | Interrupt | `130` |
>
> **A workspace with a repository of its own** gets one line on stderr of `kleya space status`: `workspace 'agent-1' has a repository of its own, which is not the one of the Space: other hosts do not see its commits. How to bring them over is in the troubleshooting guide`. `--json` has all that the daemon answered under `checkouts`, or `null` if it did not.
>
> **`checkouts`** is a request of its own and no field of `status`, because an older `kleya` refuses a `status` with a field that it does not know. The daemon answers from its store, without the mount and without Git.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Type the section "Begin with `jj`" of the [Spaces Guide](../docs/spaces.md#begin-with-jj) line by line in a new Space with real mounts. The test reads the commands from the page. Make a checkout with `--from` for each `--vcs`, on a branch, a commit and a revision that does not exist, in a workspace with files, with a program that fails or is missing at each step, and with an interrupt: what was made is gone again.

---

## Type changes

```json
{
  "$comment": "Folds into the spaces canonical-types.schema.json. New: WorkspaceCheckout, and one member each of SpaceIpcRequest and SpaceIpcResponse.",
  "$defs": {
    "WorkspaceCheckout": {
      "type": "object",
      "additionalProperties": false,
      "required": ["workspace", "state"],
      "properties": {
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "state": { "type": "string", "enum": ["empty", "own-repository"] }
      }
    }
  }
}
```

The request has `ipc_version` and `kind` (`checkouts`). The answer has `kind`, `mountpoint`, `vcs`, `repository` (`unread`, `empty` or `filled`), `branch` (absent without one) and `workspaces`, a list of `WorkspaceCheckout` with only those that this host holds and that are in one of the two states.

---

## Implementation notes

1. The daemon answers in a new module beside [`jj_setting.rs`](../../../crates/space-daemon/src/contributions/jj_setting.rs), whose reader of `.jj/repo` it uses.
2. `kleya` has the hint and the checkout in a new module `space/checkout.rs`. `git worktree remove` cannot clean up in a mount, because `ws/<ws>/` itself cannot be deleted. So `kleya` deletes the files of the commit and the worktree that Git has made, and no other file.
3. `jj git init --colocate` beside a Git worktree was tried with `jj` 0.48.0 and Git 2.50.1: it warns that it is `inside a Git worktree`, imports the branches, and leaves `HEAD` detached.

---

## Merge plan

1. Apply the blocks and the type changes, and set the `**Date:**` of the pages.
2. Set `**Status:**` here to `Merged`, add `**Merged:**`, move the file to `.specs/changes/merged/` and correct its links.
3. List it under "Merged" in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- `jj git init --colocate` goes on to use the Git repository of the worktree that it runs in. A test fails if it does not.

**Decisions**

- *A repository of `jj` for each workspace.* **`jj git init --colocate` in the worktree**, and not `jj workspace add` from a repository of the Space. It is one command that a user can type, and Kleya itself is developed that way in a Space. What is lost is one operation log for all workspaces, which pull request 3 of `space_repository` brings.
- *A new branch only with `git`.* **`jj` gets a detached `HEAD`.** A branch that is checked out does not follow other hosts, and `jj` would set its bookmark back. With Git alone, commits on a detached `HEAD` are easily lost.
- *No guess of a branch.* **`--from` is needed.** An attach without it stays as fast as it is, and some workspaces are only for files.
- *The empty directories in `repo/.jj/repo/` stay.* **The message of `jj` is explained, not avoided.** Without them, the operations of other hosts would have no place, and `jj git init` in `repo/` would succeed and then fail at the first file.
- *A repository of its own is a warning.* **It is not refused.** It can be intended, for example for a second project.
- *No line in `kleya space exec`.* **Only what attaches says it.** `exec` also runs the commands that make the worktree.

**Open questions**

(None at this stage.)

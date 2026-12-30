# Change: Bring a repository into a Space and check out workspaces

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, cli

`kleya space import` will fetch an existing repository into a Space, and `kleya space ws attach --branch` will make the checkout of a workspace. Both use the version control that the Space was created with, so `jj` will work in a Space with `--vcs both` or `--vcs jj` without manual steps.

---

## Motivation

A new Space has an empty repository, and a new workspace is an empty directory. Nothing in Kleya fills them, and the documentation does not say how:

- **An existing repository.** Bringing one in is the first thing to do with a new Space. For Kleya's own repository it took four commands that a user has to know: `git remote add`, `git fetch`, `git update-ref refs/heads/main origin/main` and `git worktree add ../ws/<ws> <branch>`.
- **`jj` does not work.** With `--vcs both`, the default, every `jj` command in the Space fails with `The repository appears broken or inaccessible`, because `store/type` does not exist. No code runs `jj` to create its repository. `VcsMode` is only stored in the manifest and the leases. `ensure_skeleton` in `crates/space-nfs/src/vfs.rs` makes empty directories in `repo/.jj/repo/`, and because they exist, `jj git init` in `repo/` refuses with `The target repo already exists`. The tests of `space-daemon` build the repository by hand with a script (`JJ_REPOSITORY` in `tests/shared_work/mod.rs`).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | How the repository and checkouts are made |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | The two commands |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) and [`02-cli-surface.md`](../02-cli-surface.md) | `import` in the list of Space commands |

No type changes. User documentation: [`docs/getting-started.md`](../../docs/getting-started.md) and [`docs/spaces.md`](../../docs/spaces.md) (a section "Bring in a repository" directly after mounting), [`docs/cli-reference.md`](../../docs/cli-reference.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Jujutsu (`jj workspace`) mechanics (Add)

A new section after this one:

> ## Filling the repository
>
> `kleya` makes the repository and the checkouts with the `git` and `jj` of the user who runs it, on a host that has the Space mounted. These programs use that user's own settings and logins, so a private remote needs nothing in the Space. No hook runs that another host has made, because hooks are never shared. `kleya-spaced` sees the result like any other work.
>
> **The `jj` repository** exists once `repo/.jj/repo/store/type` does. Until then the empty directories in `repo/.jj/repo/` only wait for what other hosts have. `kleya` makes it when it is first needed and the `vcs` of the Space is `jj` or `both`. Only a host with an unlimited grant does so, since the operations of a limited one [reach no other host by themselves](../spaces/specs/02-namespace-and-vcs.md#shared-slices). On a limited host, a checkout with `jj` fails until the repository has arrived:
>
> 1. Wait until the daemon has read the shared slices once (`last_applied` in `Status`), for at most `SHARED_READ_WAIT_SECONDS` (60). If the repository of another host has arrived, use that. If the time ends first, fail and make nothing.
> 2. Run `jj git init --no-colocate --git-repo <mount>/repo/.git` in a private temporary directory, and remove its workspace with `jj workspace forget`.
> 3. Set `store/git_target` to `../../../.git`, and copy `.jj/repo/` to `repo/.jj/repo/`, without `config-id` and `config.toml`, and with `store/type` last. `jj` finds its settings for a repository by `config-id`, and a copy of it would name those of the temporary one. A run that stops before that leaves files that the next one replaces, because the repository does not exist yet.
>
> If two hosts do this at the same time, their operation logs are merged like all others.
>
> **A checkout** is made in a workspace that this host holds and that is empty:
>
> | `vcs` | Command |
> |---|---|
> | `git` | `git worktree add ../ws/<ws> <branch>` in `repo/` |
> | `jj` | `jj workspace add --no-colocate --name <ws> -r <branch> <mount>/ws/<ws>` |
> | `both` | The same with `--colocate`, which also makes the Git worktree. Its `HEAD` stays detached at the commit of the branch |
>
> **With `both`, no branch is checked out for Git.** `jj` works on commits and not on a branch, and `jj bookmark set <branch>` moves the branch when the work is ready. An agent that uses only Git there commits onto the detached `HEAD` and then runs `git branch -f <branch>`, or `git switch <branch>` first. Kleya does not run `git switch` itself: a branch that is checked out does not follow other hosts, while the operations of `jj` do, and `jj` then sets its bookmark back.
>
> `jj` can add a workspace only from another one, and a host need not have any. `kleya` therefore runs it from a temporary workspace that it writes itself: `.jj/repo` names the repository of the Space, and `.jj/working_copy/` names its current operation. The new workspace gets relative pointers, as `jj` writes them. `kleya` then makes the [managed setting](../spaces/specs/02-namespace-and-vcs.md#jujutsu-jj-workspace-mechanics) of `jj` for the repository, before the command ends, because the daemon would do so only at its next look.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
> ```

Becomes:

> ```text
> kleya space import <name> <source> [--remote <remote>]
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
>                          [--branch <branch> [--from <revision>]]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `artifact list`:

> **`import NAME SOURCE [--remote REMOTE]`** needs the Space mounted on this host. `SOURCE` is a URL or a path that Git accepts, and `--remote` defaults to `origin`. The host needs an unlimited grant, as the owner's own mount has. The command adds the remote, fetches its branches and tags, and makes the remote's default branch the branch of `repo/.git/HEAD` if the Space has no branch yet. Other branches stay `refs/remotes/<remote>/*` until a checkout needs them. It then makes the `jj` repository if the Space uses `jj`. stdout gets one line: `imported 14 branches from <SOURCE>; main is at 8d481df`. An `http` or `https` URL with a user name or password is refused, because the remote is shared with all hosts and a user name can be a token too. So is a URL that Git hands to another program (`ext::` and every other `<helper>::`), and a `SOURCE` that begins with `-`. The message does not repeat the URL.
>
> **A path**, also as a `file` URL, means nothing on another host. The command fetches from it into `refs/remotes/<remote>/*` and adds no remote, and says so on stderr. If a remote of that name exists, a path is refused. A branch that is made from such a fetch follows nothing.
>
> Repeating the command with the same source fetches again and changes no branch of the Space. A remote of that name with another URL is refused.
>
> **`ws attach NAME WS --branch BRANCH [--from REVISION]`** also makes a checkout. If `BRANCH` exists in the Space, that is checked out. If only one name under `refs/remotes/` has it, it is created from there and follows it. Otherwise it is created at `REVISION`, which defaults to the branch of `repo/.git/HEAD`. A workspace that this host already holds is not attached again. One that already has this branch checked out, or with `jj` is at its commit or on top of it, is left as it is. `--from` without `--branch` is a usage error (`2`), and `--from` is refused if `BRANCH` exists. A `BRANCH` or `REVISION` that begins with `-` is refused, and a name is passed to `git check-ref-format --branch` first. stdout gets `workspace 'agent-1' is on branch 'feat/x' at 8d481df`, and with `jj` or `both` `workspace 'agent-1' is at 8d481df, the commit of branch 'feat/x'`.
>
> **Without `--branch`**, `ws attach` makes no checkout, and says so if the workspace is empty. stderr then gets `workspace 'agent-1' is empty. To check out a branch: kleya space ws attach work agent-1 --branch <branch>`. If the Space has no commit yet, it gets `workspace 'agent-1' is empty, and so is the repository of the Space. To bring one in: kleya space import work <url or path>`. stdout and the exit code stay as they are, also if `kleya` cannot look into the workspace.
>
> | Failure | Exit |
> |---|---|
> | `SOURCE` or a name is refused, the grant is limited to workspaces (`import`, or the first use of `jj`), the remote has another URL, `BRANCH` exists and `--from` is given, `REVISION` does not exist, several remotes have the branch, the workspace is not empty, or another workspace has the branch checked out with Git (with `jj`, several workspaces can start from one branch) | `2` |
> | The Space is not mounted here, the shared slices were not read in time, or `git` or `jj` is missing, too old or fails. The message has the last line that the program printed | `74` |
> | The workspace was lost during the checkout | `75` |
>
> A checkout that fails is removed again, with the branch if the command has created it, and the workspace stays attached and empty. An interrupt does the same and exits `130`. An `import` that fails keeps what it has fetched; repeating it goes on from there.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...

Becomes:

> kleya space <init|import|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...

The bullet on `kleya space` below the list gets `import` after `init` as well.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

In the row **Spaces (local)**, current text:

> `kleya space init\|mount

Becomes:

> `kleya space init\|import\|mount

---

## Implementation notes

The result for a user:

```bash
kleya space init work --bucket my-bucket --region eu-west-1
kleya space mount work
kleya space import work https://github.com/example/project.git
kleya space ws attach work agent-1 --branch feat/x
```

On a Node, the last command is `kleya node exec dev -- kleya space ws attach work agent-1 --branch feat/x`. For this the Node has to find its daemon, which pull request 1 of [Start an agent on a Node in one step](2026-12-26-node_agents.md) changes.

Three pull requests:

1. **`import`** for Git, in a new module `crates/kleya-cli/src/space/repository.rs`. Programs run with `GIT_TERMINAL_PROMPT` unchanged, so that a login can be asked for.
2. **`ws attach --branch`** for Git.
3. **`jj`** for both. The temporary workspace has these files:

   | File | Content |
   |---|---|
   | `.jj/repo` | Absolute path of `<mount>/repo/.jj/repo` |
   | `.jj/working_copy/type` | `local` |
   | `.jj/working_copy/checkout` | Protocol buffer with the operation in field 2 and the workspace name `kleya-seed` in field 3 |

This was tried by hand with `jj` 0.48.0 and Git 2.56.1 on a local disk: two workspaces made one after the other from such a directory had relative pointers, were listed by `jj workspace list`, and had a working `git status`, `git switch`, `git commit` and `jj st`. The `git switch` is not part of a checkout any more, as [explained above](#proposed-changes). It was repeated in the review of this spec with the same `jj` and Git 2.50.1 on Linux. A real temporary workspace made with `jj git init` was tried first. It works only after `jj workspace update-stale`, which leaves a recovery commit in the Space each time.

`jj workspace add --colocate` sets the least version. The command refuses `jj` older than 0.48.0, the version that was tested. `JJ_VERSION_MIN` for contributions stays. Pull request 3 comes after J0 of [`jj_first_class`](merged/2026-12-27-jj_first_class.md#pull-requests). Without J0's setting, a workspace with a Git worktree beside its `.jj/` can lose files whenever refs and operations of two hosts differ.

Tests, with real `git` and `jj` and a loopback daemon:

- `import` of a local bare repository into an empty Space, repeated, with another URL, with a password, with a token as user name, with `ext::`, from a path and a `file` URL (no remote is added, and a checkout works), on a host with a limited grant, and into a Space that has branches.
- `ws attach --branch` for each row of both tables, for each `vcs`. The script `JJ_REPOSITORY` in the tests of `space-daemon` is replaced by the same steps.
- `ws attach` without `--branch`: the hint for an empty workspace in a Space with a branch, the other one in a new Space, and none for a workspace with one file or with a checkout. stdout and the exit code are the same in all of them.
- Two hosts: the second one gets the `jj` repository of the first, makes a workspace, and both see each other's bookmarks. With `both`, `HEAD` is detached, the branch follows when the other host moves it, and `jj config list --repo` shows the managed setting on both. No `jj` command warns that settings were copied. Two workspaces start from one branch.
- The kernel mount tests on Linux and macOS make one checkout with `both`.

---

## Merge plan

- **Order:** pull request 3 is useful only after 1 and 2, and needs J0 of [`jj_first_class`](merged/2026-12-27-jj_first_class.md#pull-requests).
- **Existing Spaces:** an existing one with `--vcs both` and no `jj` repository gets it with the next checkout.

---

## Assumptions and open questions

**Assumptions**

- `jj` keeps the format of `.jj/working_copy/checkout`. A test with the installed version fails if it does not, and then the command says that this version of `jj` is not supported.

**Decisions**

- *Who runs `git` and `jj`.* **The CLI, not `kleya-spaced`.** Only the user's own process has the user's logins and prompts. The daemon keeps its restricted runs for reading.
- *No `git switch` after a checkout with `jj`.* **`HEAD` stays detached.** Tried on 2026-12-27 with two hosts: with the branch checked out, `jj` set the bookmark back after another host had moved it. Without, the branch followed.
- *Create the `jj` repository at `init`?* **No, when it is first needed.** `init` works without a mount and on a machine without `jj`.
- *Who makes the `jj` repository.* **Only a host with full access.** A limited Node could make one that no other host sees, and its bookmarks and operations would part from the shared ones as soon as the owner makes another.
- *One command for a checkout.* **An option of `ws attach`.** A workspace without a checkout is rarely wanted, and a new command would need the same arguments.
- *No `--branch` on `kleya space mount` and `kleya space attach`.* **Left out.** `ws attach` works for a workspace that is already held, so the step can follow in every case.

**Open questions**

- *Should `--vcs` default to `git` instead of `both`?* `both` needs a recent `jj` on every host. **Recommendation:** keep `both`. The bootstrap installs `jj` on Nodes, and after this change a missing `jj` is reported by name.

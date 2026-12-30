# Change: Make `jj` safe and complete in a Space

**Status:** Merged · **Merged:** 2026-12-30 · **Date:** 2026-12-27 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to nodes bootstrap and testing

Files can disappear from a workspace of a Space today when `jj` is used there. `jj` hides the commits of a Git ref that is gone, and in a Space refs come, go and stay behind for reasons that `jj` cannot know. `kleya-spaced` will first switch that behavior off in each repository, then take remote-tracking refs and tags along when a workspace moves, and then show contributions at `refs/space/`, where `jj` does not import them. After that, `kleya space exec` will give `jj` the settings to sign commits, and Nodes will get a tested version of `jj`.

---

## Motivation

The owner decided on 2026-12-27 that `jj` is supported wherever Kleya touches repositories: Kleya is developed with `jj`, and it is to be developed with Kleya.

At the start of a command, `jj` compares the refs in `refs/heads/`, `refs/remotes/` and `refs/tags/` with those that its last operation names. It does so in a workspace with a Git worktree, and in any other after `jj git import`. If a ref is gone or was moved back, `jj` **abandons** the commits that only this ref reached, rebases what was built on them, and updates the files of the workspace. In one repository that is what a user wants after `git branch -D`. In a Space, operations travel between hosts whose refs differ, and the files of an agent vanish because of something that it did not do. Existing tests of the daemon do not show this, because their workspaces have no Git worktree. `jj workspace add --colocate`, which a Space with `--vcs both` will use, makes one.

With real mounts and `jj` 0.48.0 this happened in eight ways, listed under [What was shown](#what-was-shown). The commits stay in the repository and in the operation log each time, but an agent that goes on does not notice.

The other gaps cost work and not data: a new Space has no `jj` repository, commits of `jj` are unsigned, and the version of `jj` on a Node is whatever is newest on the day of its launch.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md) | The setting of `jj` that the daemon keeps; remote-tracking refs and tags in a contribution; place of contributions; signing with `jj`; commands for merging; Decisions |
| [`spaces/specs/01-domain-model.md`](../../spaces/specs/01-domain-model.md) | Place of contributions |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md) | Operation heads wait for refs |
| [`spaces/specs/04-mesh-and-credentials.md`](../../spaces/specs/04-mesh-and-credentials.md) | `JJ_CONFIG` in `kleya space exec` |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | Place of the contribution of a quarantine |
| [`spaces/specs/08-local-copy.md`](../../spaces/specs/08-local-copy.md) | Place of contributions; tags among what is lost |
| [`05-bootstrap-rendering.md`](../../05-bootstrap-rendering.md) | Version of `jj` |
| [`08-testing.md`](../../08-testing.md) | `jj` beside a Git worktree |

The user documentation and the messages that change with each pull request are listed under [Guides and messages](#guides-and-messages).

---

## Proposed changes

Links in the quoted text resolve from the page that it goes to. The name in brackets is the [pull request](#pull-requests) that brings a block.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Jujutsu (`jj workspace`) mechanics (Add) [J0]

At the end of the section:

> **Managed setting.** `kleya-spaced` keeps `git.abandon-unreachable-commits = false` in the settings of each `jj` repository that a leased workspace uses, whether that is the one of the Space or one in the workspace itself. Otherwise `jj` hides the commits of a Git ref that is gone, and removes their files from every workspace that is built on them. In a Space, a ref can be gone because another host has deleted it, or because it never came to this one.
>
> - **How.** `jj` keeps the settings of a repository outside of it, in the configuration directory of the user. The daemon runs `jj -R <mountpoint>/ws/<ws> --ignore-working-copy config set --repo git.abandon-unreachable-commits false`, with the home directory of the user that it runs as. It does so before `ws attach` and `mount` answer, and when a look for contributions finds a new `jj` repository or another `config-id` in it than the last one. A repository in the workspace brings its `config-id` along from another host but not its settings, so the daemon asks again on each host. A value that the repository has already on this host, also `true`, stays.
> - **Only here.** A `.jj/repo` that leads out of the Space is not followed.
> - **If it fails**, for example because the home directory cannot be written, `status` says so in `last_error`: `jj may hide commits in ws/<ws>: <reason>`. Nothing else stops. Without `jj` where the daemon runs there is no such message, because `status` names that already.
> - **What it changes for users.** The commits of a branch that was deleted or pruned stay visible until `jj abandon`. If another host rewrites a commit, both versions can show as divergent until its operations arrive. A workspace on top of it can then be stale, and `jj workspace update-stale` updates it without losing an edit.
>
> The daemon's own runs of `jj` read no settings of the user. They have a private configuration directory in the state directory of the Space, because `jj` stops in a repository with a `config-id` if it cannot write there.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Modify) [J2, J1]

Current text:

> | Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/remotes/space/<ws>/<branch>`; tags and other refs stay local; shared refs do not move |

Becomes with J2:

> | Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/remotes/space/<ws>/<branch>`; tags and remote-tracking refs only move with the workspace; other refs stay local; shared refs do not move |

J1 replaces `refs/remotes/space/` with `refs/space/` in it, and in these two lines. Current text:

> │   │   │   ├── remotes/space/<ws>/    # What other hosts contribute (written by kleya-spaced)

Becomes:

> │   │   │   ├── space/<ws>/            # What other hosts contribute (written by kleya-spaced)

Current text:

> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/remotes/space/<ws>/head` |

Becomes:

> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/space/<ws>/head` |

Also, with J2, current text:

> Otherwise it stays on this host, like a stash, a tag of a limited writer or an unfinished artifact,

Becomes:

> Otherwise it stays on this host, like a stash, a note of a limited writer or an unfinished artifact,

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Shared slices (Modify) [J1, J5]

With J1, current text:

> `refs/remotes/space/` and `refs/remotes/space-shared/` belong to `kleya-spaced`, which overwrites other changes there, and are never published. They are separate because a workspace and a branch may have the same name.

Becomes:

> `refs/space/`, `refs/remotes/space-shared/` and `refs/remotes/space/`, where contributions were shown before, belong to `kleya-spaced`, which overwrites other changes there, and are never published.

With J5, current text:

> If that fails, or the daemon finds no recent `jj`, the operations of the other host are not used here, and `status` names the reason.

Becomes:

> If that fails, or the daemon finds no recent `jj`, the operations of the other host are not used here, and `status` names the reason. Operation heads of other hosts also wait for the next pass if this one could not apply a shared ref, because Git had locked it, a commit was missing, or the ref had changed meanwhile. Otherwise `jj` would take the bookmark of that ref for one that was deleted or moved back. A ref in `refs/jj/keep/` whose commit is missing holds them up only if `jj` cannot load them without it: nobody can delete such a ref from the shared data, and no operation may need it any more. They do not wait for a branch that is in use here, which can take any time. The heads of this host are published all the same. `status` names a ref that is locked, and the lock file to delete if a Git command has left it.

At the end of the paragraph "**Git refs.**", as a paragraph of its own [J5]:

> **Marks of `jj`.** Refs in `refs/jj/keep/` are an exception to the table: they are only added, like objects. A ref in `refs/jj/keep/` that is deleted on one host, as `jj util gc` does, stays in the shared data and on the others, because their workspaces can need its commit. On the host that has deleted it, it comes back when new operation heads of other hosts arrive there, because these can name its commit, or when that host reads all shared data anew. If the commit is gone too, `jj` first tries to load the new heads in a copy. Only if it cannot, the host looks for all shared files again, and the heads wait until the commit is there. If a daemon of an earlier version has deleted one from the shared data, a host with full access that has it publishes it again, and a limited one contributes it. A list of refs takes at most `SHARED_REFS_BYTES_MAX`, which is enough for about 700,000 marks. The [listing of `union-cas`](03-sparse-storage-and-s3.md#shared-slice-publication), which keeps the commits, ends at about 800,000.

In the table of what is published, in the row of `.git/refs/`, with J5, current text:

> | Per ref, [below](#shared-slices); the stored value of a symbolic ref wins |

Becomes:

> | Per ref, [below](#shared-slices); the stored value of a symbolic ref wins, and refs in `refs/jj/keep/` are only added |

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Contributions (Modify) [J2]

Current text:

> | `repo/.git/packed-refs` | The Git branches and `jj` bookmarks that this host has made or moved, and the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc` | One workspace |

Becomes:

> | `repo/.git/packed-refs` | The Git branches and `jj` bookmarks that this host has made or moved, the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc`, and for the next holder the tags and the refs in `refs/remotes/` that are not from `kleya-spaced` | One workspace |

Also, current text:

> - **What stays.** Tags, stashes, notes, remote-tracking refs, reflogs, hooks and Git config do not leave a limited host.

Becomes:

> - **Tags and remote-tracking refs go to the next holder only.** No other host shows them. A tag whose objects are missing here, or whose name is too long, is left out and listed under `local_only`. A remote-tracking ref like that is left out too, and the next `git fetch` brings it back. So is a link such as `refs/remotes/origin/HEAD`, which `jj` does not use.
> - **What stays.** Stashes, notes, reflogs, hooks and Git config do not leave a limited host.

Also, current text:

> such as tags, stashes, configured remotes,

Becomes:

> such as stashes, notes, configured remotes,

Also, current text:

> - `jj` operations are added. Their heads replace those of this host if they contain them. Otherwise both stay,

Becomes:

> - Tags and remote-tracking refs are written if this host lacks them, and none is deleted. One that this host has deleted or moved since it had the workspace stays so, unless the last holder has moved it too. A tag that has another value here stays, and the contributed one is kept at `refs/space-diverged/tags/<tag>-<endpoint_short>`. Of two values of a remote-tracking ref, the commit that contains the other is kept, or else the contributed one. The next `git fetch` corrects it.
> - `jj` operations are added, and their heads come last: in one transaction with all these refs, or in a [local copy](08-local-copy.md) after Git has written the refs. So a program that runs `jj` meanwhile, or a daemon that is killed, never leaves an operation whose refs are still to come. The heads replace those of this host if they contain them. Otherwise both stay,

Also, current text:

> It would otherwise publish the branches and artifacts of the last holder as shared.

Becomes:

> It would otherwise publish the branches, tags and artifacts of the last holder as shared.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Contributions (Modify) [J1]

Current text:

> | Branch or bookmark `<branch>` | `refs/remotes/space/<ws>/<branch>` |

Becomes:

> | Branch or bookmark `<branch>` | `refs/space/<ws>/<branch>`, for Git `space/<ws>/<branch>` |

Also, current text:

> | Current commit | `refs/remotes/space/<ws>/head`, so work without a branch is visible too |

Becomes:

> | Current commit | `refs/space/<ws>/head`, so work without a branch is visible too |

Also, current text:

> A branch and a workspace may have the same name. `refs/remotes/space/` belongs to `kleya-spaced`, which replaces what programs change there.

Becomes:

> `refs/space/` belongs to `kleya-spaced`, which replaces what programs change there. It is not below `refs/remotes/`, because `jj` would import what is there as remote bookmarks. These come and go with the work of others, fill the operation log, and make the unfinished commit of another host immutable.

Also, current text:

> With `jj`, run `jj git import` first. The merged objects become part

Becomes:

> With `jj`, make a branch of it first: `git branch <name> space/<ws>/<branch>`. In a workspace with a Git worktree the next `jj` command has it as a bookmark, and in one without, `jj git import` brings it. The merged objects become part

Also, current text:

> shows them at `refs/remotes/space/<ws>@epoch-<E>/`

Becomes:

> shows them at `refs/space/<ws>@epoch-<E>/`

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Shared slice publication (Modify) [J5]

Current text:

> A ref or operation head whose objects are missing is not applied and is reported, and the others are applied all the same.

Becomes:

> A ref or operation head whose objects are missing is not applied and is reported. Other refs are applied all the same, but operation heads [wait](02-namespace-and-vcs.md#shared-slices) for one that is missing. A pass that begins by publishing heads of the last one applies only heads that the bucket had before the last one looked at the refs.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Merging Nodes (Modify) [J1]

Current text:

> With `jj`, it runs `jj git import` first and then finds them as `<ws>/<branch>@space`. It merges them

Becomes:

> `git for-each-ref refs/space` lists them. With `jj`, it makes a branch of each with `git branch <name> space/<ws>/<branch>`, which is then a bookmark. It merges them

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (`git` and `jj`) (Modify) [J3]

Current text:

> It does not configure `jj`, whose commits are unsigned unless the user has set up signing.

Becomes:

> For `jj` it sets `JJ_CONFIG`, as described [below](#signing-with-jj).

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (`git` and `jj`) (Add) [J3]

At the end of the section:

> ### Signing with `jj`
>
> **`jj` signs commits when it pushes them**, not each time that it takes a snapshot. Until then `jj log` shows them as unsigned. `jj sign -r <revisions>` signs at any other time, for example work that is merged inside the Space and never pushed by its author. Signing gives a commit a new ID, and rebases what is built on it.
>
> `kleya space exec` sets `JJ_CONFIG` to a list of paths, of which a later one wins:
>
> 1. If the caller has no `JJ_CONFIG`: the paths that `jj config path --user` prints. Before them come `/etc/jj/config.toml` and `/etc/jj/conf.d`, as far as they exist, because `jj` reads them only while `JJ_CONFIG` is not set. `jj` older than 0.43.0 never reads them, and does not get them. With settings of the system, the paths of the user are also at the very start of the list, because `jj config set --user` writes to the first file in it that exists.
> 2. If the caller has one: its paths, unchanged. Only the directory that an outer `kleya space exec` has added is left out. An empty `JJ_CONFIG`, with which `jj` reads no settings, stays a choice of the caller there too.
> 3. The directory `jj/<space>/<ws>/revset` in the [runtime directory](../../core/specs/03-capability-bus-ipc.md), which only `kleya` writes (mode `0500`), with the file `kleya.toml`. It has no secret and stays there after an unmount.
>
> | Setting in the file | Value |
> |---|---|
> | `signing.behavior`, `signing.backend` | `"drop"`, `"ssh"` |
> | `signing.key`, `signing.backends.ssh.program`, `signing.backends.ssh.allowed-signers` | As for Git above, the key without `key::` |
> | `revsets.git-sign-on-push` | `"~signed() & mine()"`. For `jj` older than 0.47.1, which does not know it, `git.sign-on-push = true` instead, in the directory `switch` in place of `revset` |
> | `git.abandon-unreachable-commits` | `false`, the [managed setting](#jujutsu-jj-workspace-mechanics), for a repository that the daemon has not seen yet |
>
> The signing settings replace those of the user, as they do for Git, because the user's own key is not on a Node. All others stay. `jj config set --user` goes on to write to the user's file. If that does not exist yet, it fails with the path of the directory of `kleya`, or of a file in `/etc/jj`, in its message, and the user has to create the file first. No mode stops root there, so for root `exec` creates the file, empty, if the caller has no `JJ_CONFIG`.
>
> Two differences remain. Settings of the repository or workspace (`jj config set --repo`) win over the list, so a user who has set another `signing.backend` or `signing.backends.ssh.program` there signs with their own key. `signing.key` alone changes nothing, because `kleya` always signs with the key of the workspace. And `ui.editor` and `ui.color` in `/etc/jj` win over `EDITOR`, `VISUAL` and `NO_COLOR`, because `jj` takes every path in `JJ_CONFIG` for one of the user.
>
> - **Without signing**, `JJ_CONFIG` stays as it was: without `jj` on the `PATH` of `exec`, or without `commit_signing`. The same holds if `jj` is older than 0.39.0, reports a mistake in the user's settings or does not answer within `EXEC_JJ_TIMEOUT_SECONDS`, or if the file cannot be written. `exec` then says on stderr why `jj` does not sign, and starts the program.
> - **If the daemon cannot sign**, `jj git push` fails with its message, exits `255` and pushes nothing. All other commands work, because they need no signature.
> - **A push without a signature** is possible: outside `kleya space exec`, and with `git push`, because Git signs no commit that exists. `jj` also leaves commits of other authors unsigned, and those that it takes for immutable. A remote that wants signatures has to demand them itself.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Decisions (Add)

> - *No commit is hidden because of a ref.* **A setting of `jj`, in every repository of a Space.** Refs and operations of several hosts cannot always arrive in an order that `jj` reads correctly: a branch that another host deletes, moves back or prunes looks the same in any order. The price is that commits of deleted branches stay visible until `jj abandon`. [J0]
> - *Tags and remote-tracking refs go along.* **To the next holder, not to every host.** The operations of `jj` name them, and a missing one deletes the bookmark. Others have no use for them. [J2]
> - *Contributions are no remote.* **`refs/space/`, not `refs/remotes/space/`.** `jj` has no setting that leaves out one remote at import. Git resolves `space/<ws>/<branch>` in both places. The cost is that `git branch -r` does not list them, and that `jj` needs a branch before it can use one. [J1]
> - *`jj` signs at the push.* **Not each snapshot.** Three commits with twelve edits took 15 signatures the other way, 3 more for one rebase, and 3 in all at the push. With a signature for each snapshot, not even `jj status` would work while the daemon cannot sign. [J3]

### `.specs/spaces/specs/01-domain-model.md` → Required query patterns (Modify) [J1]

In the row "Show what other hosts contribute":

Current text:

> `refs/remotes/space/` lookups

Becomes:

> `refs/space/` lookups

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Modify) [J3]

Current text:

> (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`) for `git` when `commit_signing` is enabled

Becomes:

> (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`, `JJ_CONFIG`) for `git` and `jj` when `commit_signing` is enabled

Also, current text:

> while signing `git` commits locally through

Becomes:

> while signing `git` and `jj` commits locally through

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Restoring and deleting a quarantine (Modify) [J1]

Current text:

> has to be in the history of a ref of this host outside of `refs/remotes/space/`;

Becomes:

> has to be in the history of a ref of this host outside of `refs/space/` and `refs/remotes/space/`;

Also, current text:

> are shown at `refs/remotes/space/<ws>@epoch-<E>/`

Becomes:

> are shown at `refs/space/<ws>@epoch-<E>/`

### `.specs/spaces/specs/08-local-copy.md` → Git (Modify) [J1]

Current text:

> only new objects, `refs/remotes/space/`, `refs/remotes/space-shared/`, `kleya-space/allowed_signers`,

Becomes:

> only new objects, `refs/space/`, `refs/remotes/space-shared/`, `kleya-space/allowed_signers`,

### `.specs/spaces/specs/08-local-copy.md` → What `ws flush` promises (Modify) [J2]

Current text:

> - what this host [does not contribute](02-namespace-and-vcs.md#contributions), such as tags and stashes,

Becomes:

> - what this host [does not contribute](02-namespace-and-vcs.md#contributions), such as stashes and notes,

### `.specs/05-bootstrap-rendering.md` → Template body (Add) [J4]

After the paragraph that begins "The [embedded template]":

> `jj` is installed in the version that the tests of Kleya use, `JJ_CLI_VERSION` of `kleya-bootstrap-assets`. CI on Linux installs the same one. Its on-disk format and its merging of operations are not a stable interface, so a new version comes with a pull request that runs those tests.

### `.specs/08-testing.md` → Regression coverage (Add) [J0]

> - Run each test of `jj` with workspaces that have a Git worktree beside them and with ones that have none. Between two hosts, limited or not: no `jj` command on either side hides a commit or removes a file that its user did not touch, after contributions were shown and withdrawn, after another host deleted or moved back a branch, and after the workspace went to another host with a pushed bookmark, a tag, or work on top of a shared branch.

---

## Implementation notes

### What was shown

All of this ran on 2026-12-27 with `jj` 0.48.0 and Git 2.50.1 on Linux, with kernel mounts, two or three hosts in one test process and a local store. The author used the branch `feat/copy-contributions` at 7f8034fd, and a review repeated it on `main` at 92a4507a and added the rows from 3 on. "L" is a host that is limited to a workspace, "O" the owner with full access. Each loss is `Abandoned <n> commits that are no longer reachable` in L's next `jj` command, with the files of these commits removed.

| # | Steps | On `main` | With J0's setting |
|---|---|---|---|
| 1 | L works in `agent-1` without a bookmark. O runs `jj`, which imports `refs/remotes/space/agent-1/head`. O's operations reach L | Two commits and their files gone in 4 of 4 set-ups: L limited or not, with or without a Git worktree. Without one, after `jj git import` on both | Nothing lost |
| 2 | L pushes the bookmark `feat` with `jj git push`, goes on and releases. Another limited host attaches the workspace | One commit and its file gone, and the bookmark deleted | No file lost. The bookmark is deleted, which J2 ends |
| 3 | L makes a commit, `git tag v1`, goes on, and the workspace moves | One commit and its file gone | Nothing lost but the tag, which J2 brings |
| 4 | L works on top of `base@space-shared`, and the workspace moves to a host that has not read the shared slices since | One commit and its file gone | Nothing lost |
| 5 | L works on top of a shared branch. O deletes it with `jj bookmark delete` | The commit and its file gone from the workspace of L | Nothing lost |
| 6 | The same with `git branch -D` | The same | Nothing lost |
| 7 | O moves the branch back, as `jj undo` does | The same | Nothing lost |
| 8 | A Space with `--vcs git`, and `jj git init --colocate` in the workspace, then as in case 2 | The same as in case 2 | No file lost. The bookmark is deleted, which J2 ends |

The pruning of `jj git fetch` was not run. It deletes refs as in case 6.

**Without loss**, on `main`: `jj workspace forget` for the workspace of the other host, which gets a new commit with all files; a bookmark that both hosts have moved (`space-diverged/`); Git and `jj` in turns in one workspace; a grant that no longer names the workspace, and later does again (`jj` stops with `Read-only file system` in between); a commit that O rewrites, which L's work is rebased onto. `jj abandon` on O takes the files of the abandoned commit from L too. That is what the command means, and the setting does not change it.

**A branch that is checked out with `git switch`.** If L has done that and O moves the branch, the operations are applied and the branch is not, and `jj` on L sets the bookmark back. No commit was lost, because `space-shared/` names the one of O. Without `git switch` the branch follows. So checkouts with `jj` leave `HEAD` detached.

Also found:

| Steps | Result |
|---|---|
| `jj config set --repo` for anything, on `main` | `jj` writes `repo/config-id`. The daemon's own `jj` then fails, because its home directory `/nonexistent` cannot be written: `ws flush` and `ws release` fail, and commits and branches are not stored. With a private directory (J0) it works |
| `jj util gc --expire=now` on O, then `git gc --prune=now` on L, both with full access | O deletes `refs/jj/keep/` refs that L needs, and the deletion is shared. Git on L then deletes the working-copy commit, and `jj` there stops with `Object … not found`. O still has the objects. Both commands have to be given with these options, since `jj` keeps two weeks and `gc.auto` is 0 (J5) |
| J1 as first proposed, with a leftover ref in `refs/remotes/space/` | It became a shared ref and spread to every host. So the old place stays managed |
| J1 without J0's setting: the old refs are replaced by new ones | The next `jj status` abandoned two commits and removed the files. With the setting nothing was lost |
| Contributions at `refs/space/` in case 1, without the setting | Nothing lost in 4 of 4, and no imports in the operation log |
| Tags and `refs/remotes/` written on the next host if missing, without the setting | Cases 2, 3 and 8 lose nothing. Case 4 does |
| O rewrites a commit below L's work, with the setting | No file lost. L sees a divergent commit until the operations of O arrive, and then has to run `jj workspace update-stale` |
| A new Space with `--vcs both` | No `jj` command works, because nothing makes the repository ([`space_repository`](../2026-12-26-space_repository.md)) |
| `jj` in `kleya space exec` on a Node | It has the author from `JJ_USER` and `JJ_EMAIL`, no signature, and no setting of the operator |
| `jj git fetch` and `push` in mounts, with a local remote | Work on both kinds of hosts |
| This repository (about 1,000 files) in a mount and on the disk | `jj workspace add` 4.0 s and 0.16 s; `jj status` 0.09 s and 0.01 s |

Other ways to set J0's setting were tried and do not hold. A file `config.toml` in `repo/.jj/repo/` is moved away by the first `jj` that sees it, also by the daemon's own, and it is ignored once there is a `config-id`.

The failures of [`jj` in mounts on macOS](../2026-12-26-macos_mount_files.md) were not repeated here.

### Pull requests

In this order. J0 ends every loss of files that was found, and J2 the loss of bookmarks and tags, so both come before anything that makes `jj` easier to use. Each is complete by itself.

| PR | Content | After | Tests |
|---|---|---|---|
| J0 | The managed setting, and a private configuration directory for the daemon's `jj` | — | Cases 1 to 8, each of which has to fail without the setting; a repository with a `config-id`, also one from another host, with `true` set by the user, and in the workspace itself; a pointer that leads out of the Space; `jj` made after the attach; a home directory that cannot be written, and no `jj`: the reason in `status`, and everything else works |
| J2 | Tags and remote-tracking refs go to the next holder, and operation heads come last | J0 | The bookmark in case 2 and the tag in case 3 are there, also with `--vcs git`; a remote-tracking ref that is older, newer or unrelated, and a tag that differs; a tag object; a workspace that is taken over by a host with full access publishes none of them; a ref that Git holds locked; a daemon that is killed before the heads; contributions between hosts of both versions |
| J1 | Contributions at `refs/space/`, with the [move](#moving-existing-repositories) | J0 | Case 1 without the setting; the move, with an old ref that `jj` has imported, and with one host of the old version; an old ref is never published; a branch or workspace named `space`; loose refs in `refs/space-diverged/`; `space/<ws>/<branch>` in `git log`, `git merge` and `git branch`; a program's own refs in `refs/space/` are replaced |
| — | Pull request 3 of [`space_repository`](../2026-12-26-space_repository.md): the `jj` repository and checkouts | J0 | There |
| — | Pull request C5c of [`space_without_mount`](../2026-12-26-space_without_mount.md#jj-in-a-copy-c5c): `jj` in a local copy | J0, J2, C5 | There |
| J3 | Signing through `JJ_CONFIG`, with the guides | — | A commit pushed by `jj` in `space exec` passes `kleya space verify-commit` and `git verify-commit`; `jj sign`; aliases of the user, `conf.d` and `/etc/jj` still work, with and without a `JJ_CONFIG` of the user; `jj config set --user` with and without a file; no `jj` on the `PATH`; `jj status` and `jj git push` while the daemon cannot sign; `jj` 0.39.0 signs at the push too |
| J4 | One version of `jj` in the bootstrap and in CI | — | The snapshot of the bootstrap; a test that the installed version is the tested one |
| J5 | `refs/jj/keep/` refs are only added to other hosts, and heads wait for refs that could not be applied | J0 | The two commands of the table above; a ref that Git holds locked during a pass with a new head |

J3 and J4 depend on nothing and can start at once. The attribute files of macOS (dogfooding 65 and 67) stay with [`macos_mount_files`](../2026-12-26-macos_mount_files.md), whose tests on macOS should include `jj` with a Git worktree.

**J0.** The daemon already runs `jj` on its own mount in [`tools.rs`](../../../crates/space-daemon/src/contributions/tools.rs). `plain_command` there gets `HOME` and `XDG_CONFIG_HOME` in a directory of mode `0700` that ends with the local store. The command for the setting is the one exception that needs the real `HOME` and, if set, `XDG_CONFIG_HOME`, and no other variable but `PATH`. Ask for the value first, with `config list --repo`. A user who runs `jj` with another `XDG_CONFIG_HOME` than the daemon is not covered. J3 covers that in `kleya space exec`.

**J2.** `contributed_branches` in [`contribution.rs`](../../../crates/space-core/src/shared/contribution.rs) chooses the refs, and `shown_refs` there must go on to ignore the new ones. Their tips count as needed objects in [`repository.rs`](../../../crates/space-daemon/src/contributions/repository.rs). Objects that were fetched on this host are contributed today, so the contribution should grow by the refs only. Measured with a remote of 5,000 branches: the first flush uploads 125 KB more and later ones nothing more, a flush takes 25 ms longer, and a new holder needs 1.5 seconds. Each remote-tracking ref that differs on the new holder costs one question to Git, 7 to 12 ms. `ANCESTRY_QUESTIONS_AT_ONCE` of them run at the same time, so a move with 500 such refs takes 2 seconds and not 6. In [`restore.rs`](../../../crates/space-daemon/src/contributions/restore.rs), `restore` calls `restore_operations` before `change_until_done`. Split it: the files of operations and tables first, then the refs and the heads in one transaction. An earlier text had the heads in a transaction of their own after the refs. A daemon that is killed between the two would then have noted the contribution as taken without its operations. The transaction of Git in a local copy fails as a whole if the disk takes the names of two refs for one. The refs without room are therefore found first, as [`08-local-copy.md`](../../spaces/specs/08-local-copy.md#names-that-the-disk-takes-for-one) says. The next holder must not take them for deleted, so [`without_room.rs`](../../../crates/space-core/src/shared/without_room.rs) gives them their names back in the contribution.

**J1.** `MANAGED_REMOTE` in [`refs.rs`](../../../crates/space-core/src/shared/refs.rs) has the place. Changing the constant alone breaks four things:

- `class` must know three managed places, of which `MANAGED_REFS` is the list: `refs/space`, `refs/remotes/space-shared` and the old `refs/remotes/space`.
- `repository.rs` (twice), `restore.rs` and [`contribute.rs`](../../../crates/space-daemon/src/service/contribute.rs) test names with `starts_with(MANAGED_REMOTE)`, without a slash. That includes `space-shared` today and would include `refs/space-diverged/` afterwards. They need `class` or the list of the three.
- A ref named `refs/space` itself, which any program can make, is in the way of the directory, as a file or in `packed-refs`. It is removed when something is shown.
- `local_copy/rules.rs` in `space-core`, `OWN_REFS` in `local_copy/refs.rs` of `space-daemon`, `slices.rs` and tests name the place as text.

The names that a snapshot has do not change, so hosts of both versions read each other's contributions (found by reading).

**J3.** `git_signing_env` in [`service.rs`](../../../crates/space-daemon/src/service.rs) gives the settings. `kleya` writes the file and builds the list, because only it runs with the environment of the user. `jj config path --user` prints one path for each line. It is only asked without a `JJ_CONFIG`. It then fails only if `jj` cannot read the settings of the user, and no other command of `jj` works either: say so, and leave `JJ_CONFIG` alone. The settings need no new field in `exec-env`, since `kleya` reads them from the `GIT_CONFIG_*` variables there. An older daemon therefore works too. A directory is used and not a file, because `jj config set --user` writes to the first file of the list that it can use, and was seen to write into a file of mode `0400`. Two versions of `jj` can run in one workspace at the same time, so each form of the file has a directory of its own. `jj` 0.39.0 makes no repository beside a Git worktree, so its test has none. With two files in the list, it asks on a terminal which one `jj config set --user` is to write, and proposes that of the user.

**J4.** Line 40 of [`setup_devbox.sh.j2`](../../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) becomes `jj-cli@<version>`, and `cargo install jj-cli` in [`ci.yml`](../../../.github/workflows/ci.yml) gets `--version`. The macOS jobs go on with `brew install jj`, which cannot install an older version, and so show early what a new one breaks.

**J5.** `try_heads` in [`heads.rs`](../../../crates/space-daemon/src/publication/heads.rs) returns early for fewer than two heads, so the rule cannot be a part of the trial: most new heads just follow the last one. Four things that an earlier text did not say:

- The rule for `refs/jj/keep/` belongs to the shared slices and not to contributions, where a missing ref never deletes one. The shared data keeps the ref too. If it did not, a host that mounts the Space later would lack it. The list of refs therefore only grows, by about 100 bytes for each commit of `jj`, less than the commit itself takes in `union-cas`, which only grows as well.
- A host with full access publishes heads that have waited for a flush at the start of the next pass, before that pass looks at the refs. It took the heads of others from the bucket at the same moment, so these came before their refs. It now uses the heads that it had read before the last look at the refs.
- `jj util gc` on a host deletes the marks that the operations there do not need. An operation that comes later can need one of them, and `git gc --prune=now` would then delete its commit: `jj` stopped with `Object … not found` in every command. So new heads bring these marks back.
- A lock that a killed Git command has left would hold up the operations of other hosts for good without a word. So `status` names it.

### Guides and messages

| PR | What changes |
|---|---|
| J0 | [`docs/spaces.md`](../../../docs/spaces.md): with `jj`, commits of deleted branches stay until `jj abandon`, and when to run `jj workspace update-stale`. [`docs/troubleshooting.md`](../../../docs/troubleshooting.md): the new line of `status`, and how to get commits back that `jj` has hidden before this change (`jj op log`, `jj bookmark create rescued -r <commit>`, `jj rebase -s @ -d rescued`) |
| J2 | `docs/spaces.md`, "Some things stay on their host": no tags. "Merging the work of several agents": `git switch main` stays for a Space with Git only. In one with `jj` as well, the example is `jj new main <name> -m "merge"` and `jj bookmark set main`, and says that `git switch` would keep the branch from following others. [`docs/cli-reference.md`](../../../docs/cli-reference.md): another example than `refs/tags/v1` for `local_only`. The [skill](../../../skills/using-kleya/SKILL.md) where it says that tags stay |
| J1 | `docs/spaces.md`, "Commits of other hosts" and "Merging the work of several agents": `git for-each-ref refs/space` for `git branch -r --list 'space/*'`, and `git branch <name> space/agent-1/feature` for `agent-1/feature@space`. The skill and `docs/troubleshooting.md`: `refs/remotes/space/<ws>@epoch-<E>/`. The messages in `service/quarantine/commits.rs` build the name from the constant, and the one in `contributions/restore.rs` names `space/<ws>/head`, which Git resolves in both places |
| J5 | `docs/spaces.md`, "Using `jj` in a Space": `jj util gc` cleans up on its own host only. `docs/troubleshooting.md`: the line of `status` about a lock, with a pointer from the skill |
| J3 | `docs/spaces.md` on signing: when `jj` signs, what is not signed, and that commit IDs change at the push |

**What users of Git see with J1:** `git log --all` shows the commits of others as before. `git log` does not print their ref names unless it gets `--clear-decorations`. `git clone` and `git fetch` from a mount bring neither the old nor the new refs, and `git clone --mirror` brings both. `git merge`, `git log`, `git branch <name>` and `git switch --detach` accept `space/<ws>/<branch>`. All of this was tried with Git 2.50.1.

### Moving existing repositories

A daemon with J1 copies all old refs to the new place when it mounts the Space or prepares a local copy for the first time, and notes that in the local store. Its passes over the contributions delete what is at the old place. It needs no `jj git import`: with J0's setting, `jj` drops the remote bookmarks `<ws>/<branch>@space` at its next import and hides no commit. If the setting could not be made, or if the user has set it to `true`, the old refs stay until it is `false`. They also stay until a workspace that uses the `jj` repository of the Space is held, because the setting is only made and known then: a pass right after the mount would otherwise delete them before `ws attach`.

What an earlier version has shown in between is not lost. When the old refs go, workspaces that differ are looked at again in the same pass, also if their lease has not changed, and a restored quarantine that is only at the old place is copied.

An earlier draft moved the refs in one transaction when a contribution is shown. That would leave most of them behind: a daemon does not show again what has not changed since the last time, nor what a restored quarantine shows. And with a setting that is missing, nothing would say later which of the two places is the newer one.

Hosts can be updated at different times. One with an old version goes on to use the old place in its own repository, and its operations go on to name `@space`, which does no harm on a host with J0. A host without J0 can lose files as today, so update every host of a Space to J0 soon. A host that goes back to a version without J1 shows both places, and would publish `refs/space/` as shared refs. So do not go back on a host with full access.

### A short script for case 2

It needs only `jj` and Git. The second `jj status` hides both commits, and the files `w` and `x` are gone. With `jj config set --repo git.abandon-unreachable-commits false` before it, they stay:

```bash
export JJ_USER=T JJ_EMAIL=t@example.com JJ_CONFIG=/dev/null; cd "$(mktemp -d)"
export XDG_CONFIG_HOME=$PWD/config # jj keeps settings of repositories there
git init -q --bare -b main origin.git; mkdir host && cd host; jj git init --quiet --colocate; jj git remote add origin ../origin.git
echo x > x; jj commit --quiet -m base; echo w > w; jj commit --quiet -m "pushed work"
jj bookmark create --quiet feat -r @-; jj git push --quiet --bookmark feat; echo u > u; jj status; ls
cp -a . ../next; cd ../next # the next host has everything but the remote-tracking refs
git for-each-ref --format='delete %(refname)' refs/remotes | git update-ref --stdin
jj status; ls; jj bookmark list --all
```

### Other change specs

| Change spec | What it means here |
|---|---|
| [`space_repository`](../2026-12-26-space_repository.md) | Its pull request 3 makes checkouts with a Git worktree, and with them the losses above. So it needs J0, and sets the managed setting itself when it makes the repository |
| [`space_without_mount`](../2026-12-26-space_without_mount.md) | C5c needs J0 and J2, and works with contributions at both places. C5b rewrites the line of `08-local-copy.md` that J1 changes too: whichever is merged second uses the new name |
| [`node_agents`](../2026-12-26-node_agents.md) | J3 answers its open question on signatures of `jj` commits. The variables of `exec` get `JJ_CONFIG` |
| [`macos_mount_files`](../2026-12-26-macos_mount_files.md) | Stays the place for `._` files in the index of `jj` |
| Native Spaces (pull request 120, not merged) | Its Spaces have no Git repository and no `jj` program, so nothing here applies to them. It leaves Spaces with `--vcs git`, `jj` and `both` as they are, so everything here is needed in any case |

---

## Merge plan

1. After each pull request, apply the blocks with its name to the canonical pages, and the Decisions with its name without that name, and set the `**Date:**` of the pages.
2. There are no type changes.
3. When all of J0 to J5 are in `main`, whichever is the last, set `**Status:**` here to `Merged`, add `**Merged:**`, move this file to `.specs/changes/merged/`, and add one `../` to each of its relative links.
4. Remove this file from the list in `.specs/README.md`, and add it under "Merged".

---

## Assumptions and open questions

**Assumptions**

- `jj` goes on to import only `refs/heads/`, `refs/remotes/` and `refs/tags/`, and to know `git.abandon-unreachable-commits`. The tests of J1 and J0 fail if that changes.
- The place and form of `jj`'s settings for a repository can change. Kleya uses only the command, never the files.

**Decisions**

- *The setting first.* **J0 before J1 and J2.** An earlier draft put the loss down to the place of contributions and to refs that arrive after operations. Cases 3 to 7 lose files with both corrected as well. The setting is the smallest change, and ends all of them.
- *No wait for refs that an operation names.* **Left out.** The earlier draft held operation heads back until Git had every ref that they name. Tags that stayed behind, deleted branches and `space-shared/` never arrive, so the heads would wait for good. J5 keeps the part that ends by itself.
- *`refs/remotes/space-shared/` stays.* **It is not moved with J1.** `jj rebase -d main@space-shared` is useful, and with J0 case 4 loses nothing.
- *Signing keeps its own label.* **J3 and J4 do not wait for the others.** They touch other files.

**Open questions**

- *May Kleya set `git.abandon-unreachable-commits` in the user's configuration directory for repositories of a Space?* It is one setting for each repository, made with `jj`'s own command, and stays there after the Space is gone. **Recommendation:** yes. No other way was found that ends all eight cases.
- *(Built as recommended with J1, not confirmed by the owner.) Is it acceptable that `git branch -r` no longer lists the work of others?* **Recommendation:** yes. `git for-each-ref refs/space` lists it, and no other place was found that `jj` leaves alone and Git resolves by the same short name. Since J0 ends the loss, J1 could also be dropped if this matters more than a quiet operation log.
- *Should `jj` sign at the push or each snapshot?* **Recommendation:** at the push, with `jj sign` for work that is merged inside the Space. Whoever wants each snapshot signed can set `signing.behavior` for a command.
- *Should the `jj` settings of the operator reach a Node?* Aliases and templates would be handy, but settings can name programs that a Node would run. **Recommendation:** not by Kleya. A `RemoteJob` can write `~/.config/jj/config.toml`, and name and email arrive already.
- *Which version of `jj`, and where?* **Recommendation:** 0.48.0 on Nodes and in CI on Linux, the only one that was run here. Do not pin it on workstations, where the user's package manager decides: 0.39.0 or newer stays the condition, and 0.48.0 for checkouts that Kleya makes.
- *Should Kleya set `snapshot.auto-update-stale`?* It would spare `jj workspace update-stale` after a rewrite on another host. **Recommendation:** no. Files would then change under an agent without a command that says so.

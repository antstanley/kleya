# Change: Make `jj` safe and complete in a Space

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to nodes bootstrap and testing

Work done with `jj` in a Space can disappear from a workspace today, because `jj` takes Git refs that exist on one host only for deleted ones on the next. Contributions will move from `refs/remotes/space/` to `refs/space/`, where `jj` does not import them, and `jj` operations will arrive on a host only after every ref that they name. `kleya space exec` will then give `jj` the settings to sign commits, without replacing those of the user, and Nodes will get a tested version of `jj`. The guides will show each step with `jj` as well as with Git.

---

## Motivation

The owner decided on 2026-12-27 that `jj` is supported wherever Kleya touches repositories: Kleya is developed with `jj`, and it is to be developed with Kleya. Existing tests of the daemon use `jj` workspaces without a Git worktree beside them. `jj workspace add --colocate`, which a Space with `--vcs both` will use, makes one, and `jj` then imports the refs of Git at the start of each command. With real mounts and `jj` 0.48.0 this showed two ways to lose files from a workspace, described under [What was shown](#what-was-shown). Both leave the commits in the repository and in the operation log, but an agent that goes on does not notice.

The other gaps cost work and not data: a new Space has no `jj` repository, commits of `jj` are unsigned, and the version of `jj` on a Node is whatever is newest on the day of its launch.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Place of contributions; remote-tracking refs in a contribution; order of refs and operations; signing with `jj`; commands for merging; Decisions |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Place of contributions |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | `JJ_CONFIG` in `kleya space exec` |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Place of the contribution of a quarantine |
| [`spaces/specs/08-local-copy.md`](../spaces/specs/08-local-copy.md) | Place of contributions |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Version of `jj` |
| [`08-testing.md`](../08-testing.md) | `jj` beside a Git worktree |

User documentation in the same pull requests: [`docs/spaces.md`](../../docs/spaces.md) (commits of other hosts, merging, signing), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/cli-reference.md`](../../docs/cli-reference.md) and [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from the page that it goes to.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Modify)

Current text:

> │   │   │   ├── remotes/space/<ws>/    # What other hosts contribute (written by kleya-spaced)

Becomes:

> │   │   │   ├── space/<ws>/            # What other hosts contribute (written by kleya-spaced)

Also, current text:

> | Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/remotes/space/<ws>/<branch>`; tags and other refs stay local; shared refs do not move |

Becomes:

> | Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/space/<ws>/<branch>`; remote-tracking refs move with the workspace; tags and other refs stay local; shared refs do not move |

Also, current text:

> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/remotes/space/<ws>/head` |

Becomes:

> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/space/<ws>/head` |

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Shared slices (Modify)

Current text:

> `refs/remotes/space/` and `refs/remotes/space-shared/` belong to `kleya-spaced`, which overwrites other changes there, and are never published. They are separate because a workspace and a branch may have the same name.

Becomes:

> `refs/space/` and `refs/remotes/space-shared/` belong to `kleya-spaced`, which overwrites other changes there, and are never published.

Also, current text:

> If that fails, or the daemon finds no recent `jj`, the operations of the other host are not used here, and `status` names the reason.

Becomes:

> If that fails, or the daemon finds no recent `jj`, the operations of the other host are not used here, and `status` names the reason. The same trial tells the daemon which refs the merged operation names. The heads wait until Git has each of them with that value here, or has the value in the history of a branch or under `space-diverged/`. For `jj` a ref that is missing or older in Git was deleted or moved back by a program, and it follows by hiding commits. So refs always come before the operations that name them. If a branch cannot move because it is checked out with `git switch`, `status` says `jj operations wait for <branch>, which is checked out in ws/<ws>`. Work goes on meanwhile, and `git switch --detach` ends the wait.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Contributions (Modify)

Current text:

> | `repo/.git/packed-refs` | The Git branches and `jj` bookmarks that this host has made or moved, and the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc` | One workspace |

Becomes:

> | `repo/.git/packed-refs` | The Git branches and `jj` bookmarks that this host has made or moved, and the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc`. In a repository of `jj` also the refs in `refs/remotes/`, except `space-shared/` | One workspace |

Also, current text:

> - **What stays.** Tags, stashes, notes, remote-tracking refs, reflogs, hooks and Git config do not leave a limited host.

Becomes:

> - **What stays.** Tags, stashes, notes, reflogs, hooks and Git config do not leave a limited host. Remote-tracking refs do so only with `jj`, for the next holder, and no other host shows them.

Also, current text:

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

> `refs/space/` belongs to `kleya-spaced`, which replaces what programs change there. It is not below `refs/remotes/`, because `jj` imports what is there as remote bookmarks and notes it in its operations. These reach hosts that do not have the ref, such as the one that holds the workspace itself. `jj` would take it for deleted there, abandon the working-copy commit and remove its files.

Also, current text:

> With `jj`, run `jj git import` first. The merged objects become part

Becomes:

> With `jj`, make a branch of it first: `git branch <name> space/<ws>/<branch>`. In a workspace with a Git worktree the next `jj` command has it as a bookmark, and in one without, `jj git import` brings it. The merged objects become part

Also, current text:

> - `jj` operations are added. Their heads replace those of this host if they contain them. Otherwise both stay,

Becomes:

> - Remote-tracking refs are written if this host lacks them. If it has another value, the commit that contains the other one is kept, or else the contributed one, because `jj` has noted that. `git fetch` corrects them at any time.
> - `jj` operations are added after all these refs, in the same transaction or a later one. Their heads replace those of this host if they contain them. Otherwise both stay,

Also, current text:

> shows them at `refs/remotes/space/<ws>@epoch-<E>/`

Becomes:

> shows them at `refs/space/<ws>@epoch-<E>/`

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Merging Nodes (Modify)

Current text:

> With `jj`, it runs `jj git import` first and then finds them as `<ws>/<branch>@space`. It merges them

Becomes:

> `git for-each-ref refs/space` lists them. With `jj`, it makes a branch of each with `git branch <name> space/<ws>/<branch>`, which is then a bookmark. It merges them

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (`git` and `jj`) (Modify)

Current text:

> It does not configure `jj`, whose commits are unsigned unless the user has set up signing.

Becomes:

> For `jj` it sets `JJ_CONFIG` to the files that `jj config path --user` names, or those in a `JJ_CONFIG` that it was given, followed by a file of its own in the [runtime directory](../../core/specs/03-capability-bus-ipc.md). So all settings of the user stay, and only these are added: `signing.behavior = "drop"`, `signing.backend = "ssh"`, `signing.key`, `signing.backends.ssh.program` with the path of the running `kleya`, `signing.backends.ssh.allowed-signers`, and `revsets.git-sign-on-push = "~signed() & mine()"`. `jj` therefore signs the commits of the user when it pushes them, and `jj sign -r <revisions>` signs at any other time. It does not sign each snapshot: `jj` writes a commit for every command that finds an edit, and with a signature for each, not even `jj status` would work while the daemon cannot sign. Without `jj` on the `PATH`, or without `commit_signing`, `JJ_CONFIG` is not set for this.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Decisions (Add)

> - *Contributions are no remote.* **`refs/space/`, not `refs/remotes/space/`.** `jj` has no setting that leaves out one remote at import, and its operations travel to hosts that lack the refs. Git resolves `space/<ws>/<branch>` in both places. The cost is that `git branch -r` does not list them, and that `jj` needs a branch before it can use one.
> - *Refs before operations.* **A `jj` operation is used only where all refs that it names are.** `jj` treats a missing ref as the deletion of its commits, so half of a change is worse than none.
> - *`jj` signs at the push.* **Not each snapshot.** Three commits with twelve edits took 15 signatures the other way, 3 more for one rebase, and 3 in all at the push. Commits that are merged inside the Space and never pushed by their author need `jj sign`.

### `.specs/spaces/specs/01-domain-model.md` → Required query patterns (Modify)

In the row "Show what other hosts contribute":

Current text:

> `refs/remotes/space/` lookups

Becomes:

> `refs/space/` lookups

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Modify)

Current text:

> (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`) for `git` when `commit_signing` is enabled

Becomes:

> (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`, `JJ_CONFIG`) for `git` and `jj` when `commit_signing` is enabled

Also, current text:

> while signing `git` commits locally through

Becomes:

> while signing `git` and `jj` commits locally through

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Restoring and deleting a quarantine (Modify)

Current text:

> has to be in the history of a ref of this host outside of `refs/remotes/space/`;

Becomes:

> has to be in the history of a ref of this host outside of `refs/space/`;

Also, current text:

> are shown at `refs/remotes/space/<ws>@epoch-<E>/`

Becomes:

> are shown at `refs/space/<ws>@epoch-<E>/`

### `.specs/spaces/specs/08-local-copy.md` → Git (Modify)

Pull request C5b of [`space_without_mount`](2026-12-26-space_without_mount.md) rewrites this section. If it is merged first, change the same name in its text.

Current text:

> - **`refs/remotes/space/`, `refs/remotes/space-shared/` and `kleya-space/`** on the disk

Becomes:

> - **`refs/space/`, `refs/remotes/space-shared/` and `kleya-space/`** on the disk

### `.specs/05-bootstrap-rendering.md` → Template body (Add)

After the paragraph that begins "The [embedded template]":

> `jj` is installed in the version that the tests of Kleya use, `JJ_CLI_VERSION` of `kleya-bootstrap-assets`. CI installs the same one. Its on-disk format and its merging of operations are not a stable interface, so a new version comes with a pull request that runs those tests.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Run each test of `jj` with workspaces that have a Git worktree beside them and with ones that have none. Between two hosts, limited or not: no `jj` command on either side abandons a commit or removes a file that its user did not touch, after contributions were shown and withdrawn, after a bookmark was pushed to a remote and the workspace went to another host, and with a branch that is checked out with `git switch`.

---

## Implementation notes

### What was shown

All of this ran on 2026-12-27 with `jj` 0.48.0 and Git 2.50.1 on Linux, with the daemon of the branch `feat/copy-contributions` at 7f8034fd, two or three hosts in one test process, kernel mounts and a local store. "L" is a host that is limited to a workspace, "O" the owner with full access.

| # | Steps | Result |
|---|---|---|
| 1 | L works in `agent-1` and has not set a bookmark. O runs a `jj` command, which imports `refs/remotes/space/agent-1/head`. The operations of O reach L, and L runs `jj status` | `jj` on L abandons the working-copy commit and removes its files. 4 of 4 set-ups: L limited or with full access, with or without a Git worktree. With full access and a Git worktree, a finished commit of O was abandoned too |
| | The same with contributions at `refs/space/` | 0 of 4, and no imports in the operation log |
| 2 | L pushes the bookmark `feat` with `jj git push`, goes on, flushes and releases. Another limited host attaches the workspace, with a Git worktree, and runs `jj status` | `Abandoned 1 commits`; the bookmark `feat` is deleted, and the pushed file is gone from the workspace |
| | The same, with `refs/remotes/origin/` written on the next host before the first `jj` command | Everything is there |
| 3 | A branch is checked out with `git switch` on L, and O moves it | The operations are applied and the branch is not. `jj` on L sets the bookmark back and abandons the commit of O. If both have full access, the workspace of O becomes stale |
| | The same without `git switch` | The branch follows. If both move it, `space-diverged/` has the second commit |
| 4 | A new Space with `--vcs both` | No `jj` command works, because nothing makes the repository ([`space_repository`](2026-12-26-space_repository.md)) |
| 5 | `jj` in `kleya space exec` on a Node | It has the author from `JJ_USER` and `JJ_EMAIL`, no signature, and no setting of the operator |
| 6 | `jj git fetch` and `push` in mounts, with a local remote | Work on both kinds of hosts |
| 7 | This repository (about 1,000 files) in a mount and on the disk | `jj workspace add` 4.0 s and 0.16 s; `jj status` 0.09 s and 0.01 s |

In case 2, a next holder with full access lost nothing, and neither did a workspace without a Git worktree.

Found by reading only, not by running: the signing program accepts what `jj` passes (`-Y sign -f <file> -n git`, the commit on stdin), which was seen with another program in its place. The failures of [`jj` in mounts on macOS](2026-12-26-macos_mount_files.md) were not repeated here.

### Pull requests

In the order in which they stand in the way. J1 and J2 end a loss of files, so they come before anything that makes `jj` easier to use.

| PR | Content | After | Tests |
|---|---|---|---|
| J1 | Contributions at `refs/space/`, with the [move](#moving-existing-repositories) of old ones, and the guides and the skill for it | — | Case 1 in all four set-ups; the move, with an old ref that `jj` has imported; `space/<ws>/<branch>` in `git log`, `git merge` and `git branch`; a program's own refs below `refs/space/` are replaced |
| J2 | Refs before operations, and remote-tracking refs that go with the workspace | J1 | Cases 2 and 3; `git fetch` on the next host; a remote-tracking ref that is older, newer or unrelated there; a ref that Git holds locked; a daemon that is killed between refs and operations; operations that wait for longer than one pass, and `status` |
| — | Pull request 3 of [`space_repository`](2026-12-26-space_repository.md): the `jj` repository and checkouts, [corrected](#other-change-specs) | J2 | There |
| — | Pull request C5c of [`space_without_mount`](2026-12-26-space_without_mount.md#jj-in-a-copy-c5c): `jj` in a local copy | J2, C5 | There |
| J3 | Signing through `JJ_CONFIG`, with the guides | — | A commit pushed by `jj` in `space exec` passes `kleya space verify-commit` and `git verify-commit`; `jj sign`; aliases and `conf.d` of the user still work, also with a `JJ_CONFIG` of their own; no `jj` on the `PATH`; `jj status` while the daemon cannot sign |
| J4 | One version of `jj` in the bootstrap and in CI | — | The snapshot of the bootstrap; a test that the installed version is the tested one; everything above runs with it |

J3 and J4 depend on nothing and can start at once. The attribute files of macOS (dogfooding 65 and 67) stay with [`macos_mount_files`](2026-12-26-macos_mount_files.md), whose tests on macOS should include `jj` with a Git worktree.

**J1.** `MANAGED_REMOTE` in [`refs.rs`](../../crates/space-core/src/shared/refs.rs) has the place, and `class` there needs the new one as managed. [`slices.rs`](../../crates/space-core/src/slices.rs), `local_copy/rules.rs` and the tests name it as text. The names that a snapshot has do not change, so hosts of both versions should read each other's contributions (found by reading).

**J2.** `try_heads` in [`heads.rs`](../../crates/space-daemon/src/publication/heads.rs) already runs the trial and can hold the heads back. It gets the refs to compare from `jj` in the trial copy, with `--at-operation`. `restore_operations` in [`restore.rs`](../../crates/space-daemon/src/contributions/restore.rs) needs the same for a workspace that moves. The remote-tracking refs join the contribution in [`repository.rs`](../../crates/space-daemon/src/contributions/repository.rs), with the objects that they need. How much larger that makes the contribution of an agent that has fetched much was not measured. Measure it, and if it matters, carry only refs that the operation names.

**J3.** `git_signing_env` in [`service.rs`](../../crates/space-daemon/src/service.rs) gives the settings. `kleya` writes the file and builds the list, because only it runs with the environment of the user. `jj config path --user` prints one path for each line. A file in the list that does not exist does no harm, and `jj config set --user` writes to the first one.

**J4.** Line 40 of [`setup_devbox.sh.j2`](../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) becomes `jj-cli@<version>`, and `cargo install jj-cli` in [`ci.yml`](../../.github/workflows/ci.yml) gets `--version`.

### Moving existing repositories

A repository that `jj` has used may have noted `<ws>/<branch>@space`. If the old refs just went, the next `jj` command would take them for deleted and do once more what J1 ends. So the daemon writes the new refs, removes `refs/remotes/space/`, and if the repository of `jj` exists, runs this once before any other program can see the change:

```bash
jj --ignore-working-copy --config git.abandon-unreachable-commits=false git import
```

It removes the remote bookmarks and keeps every commit. Tried in one repository, with `space/a/head` at an unfinished working-copy commit: without this command `jj status` abandoned two commits and removed the file, and after it nothing was lost. The daemon runs it in a workspace that the host leases. Without one it leaves the old refs until the first is attached.

Hosts of the old version bring `@space` back with their operations. So update all hosts of a Space together. Until then the rule of J2 holds back operations that name a ref which is not here.

### A short script for case 2

It needs only `jj` and Git. The second `jj status` abandons both commits, and the files `w` and `x` are gone:

```bash
export JJ_USER=T JJ_EMAIL=t@example.com JJ_CONFIG=/dev/null; cd "$(mktemp -d)"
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
| [`space_repository`](2026-12-26-space_repository.md) | Two corrections to its pull request 3, both tried. In the table of checkouts, `both` must not be followed by `git switch <branch>` (case 3): `jj` works with a detached `HEAD`, and `jj bookmark` moves the branch. When it copies the repository, it must leave out `config-id`, because `jj` otherwise warns that the settings were copied from elsewhere. With its Accepted steps and these two, a checkout of a tiny repository took about half a second on each of two hosts |
| [`space_without_mount`](2026-12-26-space_without_mount.md) | C5c needs J1 and J2. Its blocks name `refs/remotes/space/`, which J1 replaces with `refs/space/` there and on the page of the copy |
| [`node_agents`](2026-12-26-node_agents.md) | J3 answers its open question on signatures of `jj` commits. The variables of `exec` get `JJ_CONFIG` |
| [`macos_mount_files`](2026-12-26-macos_mount_files.md) | Stays the place for `._` files in the index of `jj` |
| Native Spaces (pull request 120, not merged) | Its Spaces have no Git repository and no `jj` program, so nothing here applies to them. It leaves Spaces with `--vcs git`, `jj` and `both` as they are, so everything here is needed in any case |

---

## Merge plan

1. After each pull request, apply its blocks to the canonical pages and set their `**Date:**`: J1 the place `refs/space/` on all pages, J2 the order and the remote-tracking refs, J3 signing and `04`, J4 the bootstrap. The block for `08-testing.md` comes with J1.
2. There are no type changes.
3. After J4, set `**Status:**` here to `Merged`, add `**Merged:**`, move this file to `.specs/changes/merged/`, and add one `../` to each of its relative links.
4. Remove this file from the list in `.specs/README.md`, and add it under "Merged".

---

## Assumptions and open questions

**Assumptions**

- `jj` goes on to import only `refs/heads/`, `refs/remotes/` and `refs/tags/`. A test with a ref in `refs/space/` fails if that changes.
- `refs/remotes/space-shared/` can stay where it is. Its commits are also in a shared branch, so a host without the ref does not lose them. This follows from the rules of `jj` and was not run with a workspace that moves. J1 tests it.

**Decisions**

- *Two pull requests for the losses.* **J1 alone is worth merging.** It is a change of one place and ends the more frequent case. J2 needs a new order.
- *No switch in `jj` instead.* **`git.abandon-unreachable-commits = false` is used only for the move.** As a lasting setting it would keep the commits, but `jj` would still delete the bookmark in case 2, and users could not get rid of old commits.
- *`auto-update-stale` stays with the user.* **Kleya does not set it.** After J1 and J2, no stale workspace was seen that a daemon had caused. `jj workspace update-stale` keeps unsaved files in the others.

**Open questions**

- *Is it acceptable that `git branch -r` no longer lists the work of others?* **Recommendation:** yes. `git for-each-ref refs/space` lists it, and no other place was found that `jj` leaves alone and Git resolves by the same short name.
- *Should `jj` sign at the push or each snapshot?* **Recommendation:** at the push, with `jj sign` for work that is merged inside the Space. Whoever wants each snapshot signed can set `signing.behavior` for a command.
- *Should the `jj` settings of the operator reach a Node?* Aliases and templates would be handy, but settings can name programs that a Node would run. **Recommendation:** not by Kleya. A `RemoteJob` can write `~/.config/jj/config.toml`, and name and email arrive already.
- *Which version of `jj` first?* **Recommendation:** 0.48.0, the only one that was tested here and in `space_repository`. Operators need the same or a newer one on their machines.

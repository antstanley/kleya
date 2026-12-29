# Change: Keep installed packages and build files outside the mount

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to cli and testing

Programs under `kleya space exec` will keep the files that pnpm and uv install, and the intermediate build files of Cargo, in a directory on the disk of the host. The workspace will hold links to the packages, and `target/` the finished programs. An install then takes seconds and not minutes. `kleya space exec` looks first at what the project and the user have set, and leaves a tool alone if they have made a choice of their own. The directory belongs to one workspace on one host, is never uploaded, and is deleted when the Space is unmounted. Its files are not encrypted, unlike those in the mount. `.pnpm-store/` will be ignored in every workspace.

The owner asked for `virtualStoreType: global` of pnpm and for `centralized-project-envs` of uv, and agreed that `target/` of Cargo may lie unencrypted on the disk of the host. Everything else was decided without the owner. The [Decisions](#assumptions-and-open-questions) say by whom, and the open questions what is still to be confirmed.

---

## Motivation

Every file that a program creates in the mount costs calls that wait for the disk. Installers create tens of thousands of small files. Seconds, from the [measurements of the build cache](2026-12-26-spaces_cache.md#measurements) and, for Cargo, from [this change](#measurements):

| Command | In the mount | On the local disk | Files outside, project in the mount |
|---|---|---|---|
| `pnpm install` | 263 | 7.5 | 8.7 |
| `uv sync` | 36 | 2.4 | 2.5 |
| `cargo build` of one small program | 49.7 | | 31.5 |
| `npm ci` | 123 | 5.0 | No such setting |
| `pip install` | 59 | 11.0 | No such setting |

A cache does not help, because writing the files is what takes the time. pnpm and uv can both keep the files elsewhere and link to them. Neither does it by default, and a user who has to find the settings first will not.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/09-host-files.md` | The whole mechanism |
| [`spaces/specs/00-overview.md`](../spaces/specs/00-overview.md) | A non-goal |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | `HostFilesConfig`, `HostFilesStatus`, limits |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Slice 4 and host files; `.pnpm-store/` as Slice 4; `.venv` in `info/exclude`; a Decision and an Open question that this change settles |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | The encryption of the local disk does not cover host files |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | What `exec` adds |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Deletion at a teardown |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `--no-host-files`, `scratch clean --host-files`, `status` |
| [`08-testing.md`](../08-testing.md) | Coverage |
| [`spaces/README.md`](../spaces/README.md) | Index the new page |
| [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

Pages 07 and 08 are taken by [Cache](2026-12-26-spaces_cache.md) and [Spaces without a mount](2026-12-26-space_without_mount.md). User documentation changes in the same delivery: [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md). [`AGENTS.md`](../../AGENTS.md) lists the new page.

---

## Proposed changes

Links in the quoted text resolve from the page that it goes to.

### `.specs/spaces/specs/09-host-files.md` → new page (Add)

> # 09 — Host Files
>
> **Status:** Draft · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Scope:** spaces
>
> **Read first:** [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).
>
> Host files are packages and build files that tools keep on the disk of the host while the project itself is in the mount. They can be made again from the project, are never uploaded, and are not encrypted. Losing them costs an install or a build.
>
> ---
>
> ## Responsibilities
>
> 1. Give pnpm, uv and Cargo a directory outside the mount, for programs under `kleya space exec`.
> 2. Leave every choice of the project and the user in force, and lose nothing that they have set.
> 3. Keep the files of one workspace apart from those of another.
> 4. Delete the files when the workspace leaves the host, and show until then what they take.
>
> ---
>
> ## Directory
>
> ```text
> $XDG_CACHE_HOME/kleya/workspaces/<space_id>/<ws>/    # default below ~/.cache, mode 0700
> ├── pnpm/                 # store of pnpm, with the installed packages in v*/links/
> ├── uv/                   # cache of uv, with the environments in environments-v*/
> ├── cargo/<xx>/<hash>/    # intermediate files of one Cargo workspace
> └── config/uv/uv.toml     # written by kleya-spaced
> ```
>
> - `kleya-spaced` creates it for the first `exec-env` that asks for host files, in a workspace that this host mounts and holds. `$XDG_CACHE_HOME` is that of the daemon, and counts only if it is an absolute path.
> - Each part of the path from `kleya/` on is created with mode `0700`, or must be a directory of this user, not a link, and gets that mode. A path inside a mounted Space is refused. If the directory cannot be used, `exec` sets no variables, says why and starts the program all the same.
> - The directory for caches itself may be a link. It must belong to this user or to root, and must not be writable by every user, unless it has the sticky bit. A volume that ignores who owns a file is refused, and so are one that other hosts can use too, whose daemons do not see each other's locks, and a directory in which the local store lies. No store can be [placed](05-loopback-nfs-and-recovery.md#place-of-the-local-store) in the directory of any Space, because the daemon of that Space would delete it.
> - `store_dir` moves the local store and not this directory, which `$XDG_CACHE_HOME` alone moves.
> - The daemon that uses the directory of a Space holds a lock on it (`flock`), so that a second one of the same Space, with another state directory, does not delete at its start what programs of the first are using.
> - `kleya/workspaces/` is never deleted. A program that goes on after a [deletion](#lifetime-and-disk-space) can make its directories again with an ordinary mode, and other users still cannot enter them.
> - `uv.toml` is written by a rename, for each `exec-env` that asks for host files and finds other content, so that a full disk does not matter once it is there.
> - The store and what is installed from it are on one file system, so tools make hard links and store each file once.
> - **One directory for each workspace.** pnpm and uv reuse what an install script has built. With a common directory, what one workspace has built would run in the others without a further step. A new workspace therefore downloads its packages again, which takes seconds.
> - `exec` exports the path as `KLEYA_HOST_DIR`. A project can put other files there, such as an environment of `python -m venv`.
>
> ---
>
> ## Settings of the tools
>
> | Tool | What `exec` sets | Needed version | Older versions |
> |---|---|---|---|
> | uv | `XDG_CONFIG_DIRS`, with `config/` of the directory added at the end | 0.11.25 | `exec` sets nothing |
> | pnpm | `PNPM_CONFIG_VIRTUAL_STORE_TYPE=global`, `PNPM_CONFIG_STORE_DIR`, `PNPM_CONFIG_CACHE_DIR` | 11.23 | pnpm 11.0 to 11.22 do not know the first one and install into the mount as before. pnpm 9 and 10 ignore both |
> | Cargo | `CARGO_BUILD_BUILD_DIR`, ending in `cargo/{workspace-path-hash}` | 1.91 | Ignore it and build in `target/` as before |
>
> **The look.** The variables of pnpm and Cargo override the files of the project and of the user, and `cache-dir` in such a file would move the environments of uv to a place that Kleya does not delete. So `exec` reads these files first. If one of them makes a choice in the table, `exec` sets nothing for this tool, in all projects of the workspace:
>
> | Tool | Files | What counts as a choice |
> |---|---|---|
> | pnpm | `pnpm-workspace.yaml`; of the user `config.yaml` | `virtualStoreType`, `enableGlobalVirtualStore`, `globalVirtualStoreDir`, `virtualStoreDir`, `storeDir`, `cacheDir` |
> | uv | `uv.toml`, `[tool.uv]` in `pyproject.toml`; of the user `uv.toml` | `cache-dir` |
> | Cargo | `.cargo/config.toml`, `.cargo/config`; of the user the same names in `$CARGO_HOME` | `build-dir` or `target-dir` under `[build]`, any `include`, and under `[env]` one of the variables of Cargo below |
>
> - `exec` reads the files that the workspace tracks, and those in the start directory and all directories above it, up to `/`, because the tools look there too. With a Git worktree it lists the tracked ones with `git --git-dir=<mountpoint>/repo/.git/worktrees/<ws> -c core.fsmonitor=false ls-files -z`, and with `jj` alone with `jj --ignore-working-copy file list`, both without the `GIT_*` variables of the caller. It never uses the file `.git` of the workspace, which another host can have written and which could name a repository whose settings start a program. `GIT_NO_LAZY_FETCH` and an empty `GIT_ALLOW_PROTOCOL` keep Git from fetching what a partial clone lacks with a program that the repository names.
> - The files of the user are where the tool looks for them: `PNPM_CONFIG_HOME`, `XDG_CONFIG_HOME` and `CARGO_HOME` of the caller count, and on macOS the directory of pnpm is `~/Library/Preferences/pnpm`. pnpm 11 and 12.0 do not know the first and read the other directory, so both count.
> - Only regular files are read, without waiting for a pipe. A link in the last part of the path is followed only for a file of the user, because tools that manage such files make links. A directory of the workspace that is a link is not followed either. A file that is something else, is larger than `HOST_FILES_SETTINGS_BYTES_MAX` or cannot be parsed counts as a choice for its tool. So do more than `HOST_FILES_PROJECT_FILES_MAX` files, more than 512 directories with a tracked settings or lock file of the tool, a list of tracked files that cannot be had, and a look that takes longer than `HOST_FILES_LOOK_TIMEOUT_MS`. In these cases stderr has one line with the tool and the reason.
> - **Build scripts of Cargo.** A build script that starts Cargo for its own workspace [would wait for ever](#what-does-not-work). So `exec` reads each `Cargo.toml` that the workspace tracks, those in the start directory and above it in the workspace, and those below the start directory that are new, which `git ls-files --others --exclude-standard` lists. From each it takes the build scripts as Cargo does: `package.build`, which can be a path or a list, or else `build.rs`. Cargo has no inheritance for that field. One of these is a doubt about Cargo, and stderr names the file:
>   - A script has the word `"cargo"` or `"CARGO"` in quotes together with a command that builds or a target directory. `"rustc"` and `"rustdoc"` do not count where a script starts them as programs, as many do to ask for the version.
>   - The crate of a script has a crate under `build-dependencies` that builds with Cargo and leaves the variable in its environment: `artifact-dependency`, `aya-build`, `cargo-near-build`, `contract-build`, `cuda_builder`, `escargot`, `ptx-builder`, `sp1-build`, `sp1-helper`, `spirv-builder`, `test-binary` or `test-cdylib`. It counts for every platform, under another name (`package = "…"`), and inherited from `[workspace.dependencies]`.
>   - It has `cbindgen`, and the script has the word `expand` or reads another file than `cbindgen.toml`, which can follow the name of a directory, or `cbindgen.toml` beside `Cargo.toml` names crates under `parse.expand`. Otherwise `cbindgen` runs only `cargo metadata`.
>   - There are more than 512 build scripts or more than 2,048 `Cargo.toml`, a file that cannot be read, a script outside the workspace, no list of new files within a quarter of `HOST_FILES_LOOK_TIMEOUT_MS`, or not all of the files read within half of it and within three quarters from the begin of the look on. Only Cargo is then left alone, and not the other tools. Without a list of new files, stderr says so only if the project has a `Cargo.toml` that is tracked, or one in the start directory or above it.
>
>   A script that names `CARGO_BUILD_BUILD_DIR` takes care of it and is no doubt, also with one of these crates. Only text is read, and nothing is built for that. A script that builds another workspace or profile is not told apart, and costs only the speed. A `Cargo.toml` that cannot be parsed is one that Cargo refuses too, such as a template, so only a `build.rs` beside it counts.
> - `git`, `jj` and `uv` are started in `/`, and none from a relative directory of `PATH`, from inside a mounted Space or from host files. A version manager in their place takes its choice, and even the path of a program, from a file in the current directory.
>
> **Variables of the caller.** One that is set stays as it is, and `exec` then sets nothing for this tool. The same goes for one that the Space sets with its [credentials](04-mesh-and-credentials.md#space-attached-credentials-and-identities):
>
> | Tool | Variables |
> |---|---|
> | pnpm | `PNPM_CONFIG_VIRTUAL_STORE_TYPE`, `_ENABLE_GLOBAL_VIRTUAL_STORE`, `_GLOBAL_VIRTUAL_STORE_DIR`, `_VIRTUAL_STORE_DIR`, `_STORE_DIR` and `_CACHE_DIR`, in upper or lower case |
> | uv | `UV_PREVIEW`, `UV_NO_PREVIEW`, `UV_PREVIEW_FEATURES`, `UV_CACHE_DIR`, `UV_CONFIG_FILE` |
> | Cargo | `CARGO_BUILD_BUILD_DIR`, `CARGO_BUILD_TARGET_DIR`, `CARGO_TARGET_DIR` |
>
> An `exec` inside another one first takes back what the outer one has set, and then decides anew, also with `--no-host-files`. The outer one names its variables in `KLEYA_HOST_VARIABLES`. One of them counts as set by the caller if it no longer has the value that `exec` gives it for the outer `KLEYA_HOST_DIR`. Of `XDG_CONFIG_DIRS` only the entry of Kleya is removed.
>
> **What the look does not see.** It is made once, when `exec` starts. A file that is written, cloned or checked out later counts from the next `exec` on, a build script too. So does a settings file that is not tracked and lies below the start directory without a tracked lock file. Until then the variables of pnpm and Cargo win over it. Options on the command line win, except in pnpm 12.0 to 12.7, which puts the variable above `--config.virtualStoreType`: `--config.virtualStoreType=project` and `--store-dir` of pnpm, `--config 'build.build-dir="target"'` of Cargo, `--no-preview` and `--cache-dir` of uv.
>
> **uv.** The file has `preview-features = ["centralized-project-envs"]` and `cache-dir`. uv reads it as the configuration of the system, which ranks below that of the user, of the project, of variables and of options. So a choice of preview features wins whenever it is made: if the user or a project has `preview-features` or `preview = false`, that counts alone and unchanged. The environment is then a directory in the mount again, unless the list names `centralized-project-envs` too.
>
> - `XDG_CONFIG_DIRS` keeps its entries, or gets `/etc/xdg` first if it had none, so other programs find what they found before. Empty entries are left out, because uv 0.11.25 reads nothing after one.
> - uv reads only the first system configuration that it finds. If the host has one, in a directory of `XDG_CONFIG_DIRS` or at `/etc/uv/uv.toml`, `exec` leaves uv alone.
> - uv before 0.11.22 ends with an error at a file that has `preview-features`, for every command that reads settings, and up to 0.11.24 it warns each time. So `exec` runs `uv --version` for each `uv` in the directories of `PATH`, because a login shell can change their order. It leaves uv alone if there is none, or if one is older than 0.11.25 or gives no version. It starts none from a relative directory of `PATH` or from inside a mounted Space, where another host can have put it, and leaves uv alone if there is one.
> - A `uv` that `exec` cannot see can still be too old, such as one that a project installs into its own `.venv`. It fails with ``Failed to parse: `…/config/uv/uv.toml` ``. `--no-host-files`, or `UV_NO_CONFIG=1` for this one command, helps.
>
> **pnpm.** Its cache goes with its store, because `pnpm dlx` keeps links from the first into the second for a day: without that, pnpm 11 ended with an error after an unmount, also outside `exec`. A `.npmrc` and the field `pnpm` in `package.json` are no choice, because pnpm 11 and later do not read these settings there. A hook `updateConfig` of the project wins over the variables by itself. `nodeLinker: hoisted` makes no links, so `node_modules/` is then in the mount as before. The variable `CI` changes nothing.
>
> **Cargo.** Only the build directory moves. Finished programs, libraries and documentation stay in `target/`, where scripts look for them. A project or user with a `target-dir` of their own has decided where build files go, so `exec` does not move part of them elsewhere.
>
> **Switching it off:**
>
> | For | How |
> |---|---|
> | One command or shell | `kleya space exec --no-host-files` |
> | A project | pnpm: `virtualStoreType: project` in `pnpm-workspace.yaml`. uv: `preview-features = []` under `[tool.uv]`, or the list that is wanted. Cargo: `target-dir = "target"` under `[build]` in `.cargo/config.toml` |
> | A Space | `host_files.disabled` in its [`SpaceConfig`](01-domain-model.md#entities), with the names of the tools. A Node gets it with its next grant. It is a setting and no protection from a Node, which has the keys of the Space and can write anything to its disk |
>
> The next install or build after that writes into the mount.
>
> ---
>
> ## Links in the workspace
>
> `.venv` is a link to a directory of uv, and each entry of `node_modules/` is a link into the store of pnpm. Both are [Slice 4](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1), whose rules go by the name and cover links too. No other host ever sees them.
>
> | Situation | What a user sees | What helps |
> |---|---|---|
> | Another host takes the workspace, or a Mac and a Node take turns | Neither `.venv` nor `node_modules/`, as before | `uv sync`, `pnpm install` |
> | The files are gone and the links are left: after an unmount that has kept the local store, a crash, or `scratch clean --host-files` | `Cannot find module`, or `.venv/bin/python: no such file` | uv: `uv sync` or `uv run`. pnpm: `pnpm install`, but 11.23 to 11.27 and 12.0 to 12.6 answer `Already up to date` and repair nothing. Delete `node_modules/` first there |
> | `uv cache clean` or `uv cache prune` | The same for `.venv`. Both commands delete all environments | `uv sync` or `uv run` |
> | `pnpm store prune` | Nothing. pnpm keeps what registered projects use. While the Space is not mounted, pnpm 12 finds no project and deletes everything | `pnpm install` |
> | An older `node_modules/` or `.venv` in the mount | `exec` names it on stderr before it starts the program, because uv and pnpm 12.0 delete it without a word, and 11.23 ends with `ERR_PNPM_ABORTED_REMOVE_MODULES_DIR_NO_TTY` without a terminal. The next install, or `pnpm run` from 11.29 on, deletes the old one, which takes a while for many files. What a user has put into it is gone | `--no-host-files`, or the setting of the project |
> | An older `target/` | The first build compiles everything. The old files stay and take space | Delete `target/` |
> | uv that starts outside `exec` | It uses `.venv` while the link leads somewhere. With a dead link it ends with `File exists` | Delete `.venv` |
> | pnpm that starts outside `exec`, for example from an editor | `pnpm install` says `Unexpected store location` and makes `node_modules/` anew in the mount, and the next one under `exec` moves it back | Start it through `exec` |
>
> If a link cannot be made, uv writes a file `.venv` with the path. The mount supports links, so this does not happen there. uv replaces such a file by a link when it can.
>
> `.venv/` in a `.gitignore` covers directories and not a link, so Git would offer `.venv` for a commit, and `jj` would add it by itself. `info/exclude` of `repo/.git` therefore [names it](02-namespace-and-vcs.md#directory-layout-and-slice-routing).
>
> ---
>
> ## What does not work
>
> | Tool | What fails | Way out |
> |---|---|---|
> | pnpm | TypeScript reports `TS2307` for a package that imports what it does not declare | `packageExtensions` in `pnpm-workspace.yaml` |
> | pnpm | The same import in an ES module, if `node` is started outside `pnpm run` and `pnpm exec` | The same, or start it through pnpm |
> | pnpm | Bundlers, watchers and development servers that do not follow links, or serve only files below the project | Allow `KLEYA_HOST_DIR` in the tool, or `virtualStoreType: project` |
> | pnpm, uv | A container that mounts only the workspace finds dead links | Install inside the container, or mount `KLEYA_HOST_DIR` at the same path |
> | uv | A `uv` before 0.11.22 that `exec` has not found, see [above](#settings-of-the-tools), refuses every command | `--no-host-files`, or a newer version |
> | pnpm | A program that `pnpm add -g` has installed under `exec` stops working at the unmount, because it is a link into the store | `--no-host-files` for this command, or install it outside `exec` |
> | uv | `--active` and `UV_PROJECT_ENVIRONMENT` name an environment themselves, and uv puts it there. With `--no-cache`, `UV_NO_CACHE` or `no-cache` it is in the mount | Name a path below `KLEYA_HOST_DIR` |
> | Cargo | Scripts that read `target/*/deps`, `target/*/build` or `OUT_DIR` by path, and tests that look for a program beside their own | `CARGO_BIN_EXE_<name>`, or `target-dir = "target"` |
> | Cargo | `make` and scripts that compare the modification time of a program in `target/` see a new one after each `cargo build` | `target-dir = "target"` |
> | Cargo | A build script that starts Cargo for its own workspace and profile, with another `--target-dir`, if the [look](#settings-of-the-tools) has not recognized it. The build directory is the same for both, and the build stops at `Compiling` for ever. Cargo shows `Blocking waiting for file lock on build directory` only with `-vv`. On Linux, `exec` looks every `EXEC_STUCK_LOOK_SECONDS` whether a process waits for a lock of one that has started it, and says so on stderr | Remove `CARGO_BUILD_BUILD_DIR` from the environment of the inner one, or `target-dir = "target"` |
>
> **What stays slow.** npm and pip can only write into the project. A project can change to pnpm or uv, install in a copy on the local disk, or make its environment with `python -m venv "$KLEYA_HOST_DIR/venv"`. Kleya does not put a link in the place of `node_modules/` or `.venv`: npm replaces it by a directory, and `python -m venv` refuses it.
>
> ---
>
> ## Trust and secrecy
>
> **Not encrypted.** Everything in the directory is readable on the disk: packages, also those from private registries, and with Cargo the compiled code of the workspace, with what a build embeds, such as the value of `env!` or a file read with `include_str!`. In the mount, ignored files are encrypted, with a key that exists only in memory.
>
> | Who | Mounted Space | Host files |
> |---|---|---|
> | Programs of the same user, while the Space is mounted | Read and write everything in it | The same |
> | Other users | Nothing | Nothing (`0700`) |
> | Root | Refused by the server, but can act as the user | Reads everything |
> | Who gets the disk, a snapshot of it or a backup | Encrypted data | Everything that was not deleted, and perhaps traces of what was |
>
> Who cannot accept the last row encrypts the disk of the host, or switches host files off for the Space.
>
> **Between workspaces.** The directories keep one workspace from using by accident what another has installed. They do not stop a hostile program, such as an install script or a skill that an agent follows: it runs as the same user and can write to every workspace that this host holds, in the mount and outside. A workspace that must not be influenced belongs on a Node of its own. The rules of the [build cache](07-build-cache.md#trust) are not touched, because nothing from here is uploaded and nothing from another host is put here. What another host can write is the project. With it, it decides what is installed and built, as before, and whether `exec` leaves a tool alone.
>
> **A stolen grant** gives nothing here, because no host serves these files to another one.
>
> ---
>
> ## Lifetime and disk space
>
> | Event | What `kleya-spaced` deletes |
> |---|---|
> | `unmount` with every option, `daemon stop`, a termination signal | The directories of the Space, after the last [step](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) |
> | One of these stops at an error in step 1, 3 or 4 | Nothing until it is repeated and gets to the end, except the directories of workspaces that step 4 has released before the error |
> | The grant ends or is revoked | The directories of the Space, after the unmount that follows, also if that fails even by force |
> | A new grant before the old one ends | Nothing. If it leaves a workspace out, the directory stays until the workspace leaves the lease list |
> | `ws release`, a takeover by another host, an attach that replaces the content of the workspace | The directory of this workspace |
> | Start of the daemon, after a crash or a restart of the host | What is left of the Space, before it attaches |
>
> - **How.** A directory is first renamed to `.deleted-<ws>-<random>` beside it, which no workspace can be called, so that a new one can be used at once. Then it is removed from the inside. The daemon opens each directory relative to the one above and follows no link: a link is removed as such, also one that has taken the place of the directory. It gives itself write access to directories in it that lack it.
> - **Programs that still run** find their files missing and fail. They are not stopped. One that writes to its old path makes it anew. A daemon that ends therefore looks once more as its last act, and one that goes on after a grant looks again before the next attach. What a program writes after that stays until the next start.
> - **How long.** The answer to `Unmount` waits for the deletion for at most 5 s, and no longer than 20 s after the request, because `kleyad` gives a request 30 s in all. The daemon then goes on for up to 30 s while it ends. The next start deletes the rest.
> - **An error,** for example at files that `sudo` or a container has made as root, changes no exit code. It is logged, the answer to `Unmount` and `status` name the path that is left, `kleya` prints it on stderr, and the next start tries again.
> - **If no daemon of the Space starts again,** for example after a crash of a laptop, the files stay, readable for whoever gets the disk. `scratch clean --host-files` starts a daemon if there is none, and so deletes them. A daemon that is started with another `$XDG_CACHE_HOME` does not find them.
>
> There is no limit, because no tool can work with a part of its files. `kleya space status` shows the size for each workspace and tool, and counts a file with several names once. `exec` warns on stderr if the volume has less free than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation), and `kleya space scratch clean <space> --host-files` deletes the directories without an unmount.
>
> ---
>
> ## Local copies
>
> On a [local copy](08-local-copy.md) the workspace is on the disk already, and installs are as fast as anywhere. `exec` sets none of this there.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - uv calls `centralized-project-envs` a preview, and pnpm calls its global store experimental. Both can change with a release. The versions above were found by trying them, up to uv 0.14.0 and pnpm 12.31.0.
> - A project states its choice in files that it tracks, or in the start directory or above it.
>
> **Decisions**
>
> - *A file for uv, not `UV_PREVIEW_FEATURES`.* **The variable replaces the list of the project.** Its other features would be lost without a word. The file is below everything else. The variable is no safer with an old uv either: 0.9.30 to 0.11.18 refuse it as well.
> - *Variables for pnpm, after a look.* **pnpm before 12.23 has no place below the project for this setting.** A pnpm hook file could decide at each install, but pnpm notes its hash in the lockfile of the project.
> - *One variable for the virtual store.* **`PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE` is not set.** It would add pnpm 11.0 to 11.22. But with both, `--config.virtualStoreType=project` has no effect in pnpm 11, and pnpm 13 does not read it any more.
> - *When in doubt, nothing.* **A file that cannot be read counts as a choice.** The tool then works as it does without Kleya, only slower.
> - *One directory for each workspace.* **Separate stores, at the price of a second download.** pnpm shares what install scripts have built between all projects of a store.
> - *Delete at every end.* **An unmount that keeps the edits does not keep these files.** They are not encrypted, and an install or a build makes them again.
> - *No limit.* **Show the size and warn.** Deleting parts would break a project while it is used.
> - *No general mechanism in the mount.* **The server creates directories where it is asked to.** A program that has made a directory cannot be given a link, and the tools without a setting of their own do not accept one that is there already.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/00-overview.md` → Non-goals (Add)

> - Making the mount as fast as a local disk for tools that create tens of thousands of files. pnpm, uv and Cargo keep them [on the host](09-host-files.md), and other tools write them into the mount.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | Constant | Value | Purpose |
> |---|---|---|
> | `EXEC_STUCK_LOOK_SECONDS` | `10` | Interval at which `kleya space exec` looks for a build that waits for itself |
> | `HOST_FILES_PROJECT_FILES_MAX` | `256` | Settings files of projects that `kleya space exec` reads for each tool. More count as a choice of the project |
> | `HOST_FILES_SETTINGS_BYTES_MAX` | `1_048_576` | Largest settings file that it reads (1 MiB). A larger one counts as a choice |
> | `HOST_FILES_LOOK_TIMEOUT_MS` | `10_000` | Longest time for the whole look: the versions of uv, the list of tracked files, and reading. On a new Node the files can have to come from the bucket first |
> | `HOST_FILES_COUNT_TIMEOUT_MS` | `2_000` | Time in which `status` adds up sizes. After that it shows what it has as a lower bound |

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

In the entry **`SpaceConfig`**, current text:

> and optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks.

Becomes:

> optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `host_files` (`HostFilesConfig`) with the tools that keep their files in the mount.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`HostFilesConfig`** — `disabled`, the tools (`pnpm`, `uv`, `cargo`) for which [host files](09-host-files.md) are off in this Space. `AttachGrant` carries it.
> - **`HostFilesStatus`** — what one workspace has outside the mount: its directory, and the size for each tool.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Modify)

Current text:

> Its `info/exclude` has the pattern `._*`.

Becomes:

> Its `info/exclude` has the patterns `._*` and `.venv`. The second one is for the [link that uv makes](09-host-files.md#links-in-the-workspace), which a `.gitignore` with `.venv/` does not cover. A mount adds it to a repository whose `info/exclude` is still the one that an earlier version of Kleya wrote. A file that somebody has changed stays as it is.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Modify)

Current text:

> By default Slice 4 directories stay in-place inside `kleya-spaced`'s encrypted loopback upper store so tools sensitive to symlink `realpath` resolution (such as Node.js `node_modules`) see canonical paths and all local scratch bytes remain encrypted at rest under `kleya-spaced`'s memory-only key.

Becomes:

> Slice 4 directories are in place inside `kleya-spaced`'s encrypted loopback upper store, encrypted at rest under its memory-only key. Programs under `kleya space exec` are the exception: pnpm, uv and Cargo keep packages and intermediate build files [unencrypted on the host](09-host-files.md), and Slice 4 then has the links to them.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Modify)

Current text:

> (seeded with built-in defaults `**/target/`, `**/node_modules/`, `**/.venv/`, `**/__pycache__/`, `**/.pytest_cache/`, `**/*.local`, `**/.env.local`)

Becomes:

> (seeded with built-in defaults `**/target/`, `**/node_modules/`, `**/.pnpm-store/`, `**/.venv/`, `**/__pycache__/`, `**/.pytest_cache/`, `**/*.local`, `**/.env.local`)

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Assumptions and open questions (Modify)

In **Decisions**, current text:

> - *In-place scratch default.* **Keep Slice 4 directories such as `node_modules/` and `target/` in-place inside the encrypted local upper store and expose `kleya space scratch <path|clean>` for mount-local scratch management.** Node's module resolver resolves symlinks by default and breaks peer-dependency lookup when `node_modules` points outside the project hierarchy, while in-place upper extents preserve memory-key encryption at rest.

Becomes:

> - *Scratch in place, packages on the host.* **Ignored directories stay in the encrypted local upper store, and pnpm, uv and Cargo keep what they install or build in [host files](09-host-files.md).** Writing tens of thousands of files into the mount takes minutes. Each of the three has a setting for this. Kleya moves no directory by itself, because npm and `python -m venv` do not accept a link in its place, and Node.js looks for peer dependencies beside the real path of a package.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Assumptions and open questions (Remove)

In **Open questions**, current text:

> - Should `kleya space scratch` add an opt-in `link --unencrypted-host-scratch` helper symlinking individual build directories such as `target/` directly to `/var/tmp/kleya-space/` when compiler `mmap` workloads want to bypass loopback NFS?

It is replaced by `(None at this stage.)`. The new page answers it.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Chunking, Packlets and at-rest encryption (Modify)

In **Local host disk at-rest encryption**, current text:

> Persists dirty Slice 3 workspace writes and in-place Slice 4 scratch files as

Becomes:

> Persists dirty Slice 3 workspace writes and the Slice 4 files in the mount, but not [host files](09-host-files.md), as

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Assumptions and open questions (Modify)

In **Decisions**, current text:

> **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers.

Becomes:

> **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers. [Host files](09-host-files.md#trust-and-secrecy) are the exception: tools read and write them directly, so they are not encrypted.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Add)

> - **Settings of tools.** `kleya space exec` also adds the variables with which pnpm, uv and Cargo use [host files](09-host-files.md#settings-of-the-tools). They hold paths and no secret.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Add)

> After the last step the daemon deletes the [host files](09-host-files.md#lifetime-and-disk-space) of the Space, whether the local store is deleted or retained. If the teardown stops at an earlier step, they stay until it is repeated. They are no reason to retain a store and are not reported as unflushed.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space scratch <path|clean> <name>
> ```

Becomes:

> ```text
> kleya space scratch path <name>
> kleya space scratch clean <name> [--host-files]
> ```

Current text:

> ```text
> kleya space exec --ws <ws> [--no-watch] <name> [-- <program> [arg...]]
> ```

Becomes:

> ```text
> kleya space exec --ws <ws> [--no-watch] [--no-host-files] <name> [-- <program> [arg...]]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

At the end of the paragraph **`exec`**:

> The program gets the settings for [host files](09-host-files.md), unless `--no-host-files` is given. When the directory of a workspace is created, stderr names it once and says that it is not encrypted.

As new paragraphs:

> **`scratch clean --host-files`** deletes the [host files](09-host-files.md) of all workspaces of the Space on this host, and nothing in the mount. It asks no question, because everything can be made again. Programs that use them fail. Without a running daemon it starts one, which deletes what an earlier one has left, and then ends it. It exits `74` if something could not be deleted.
>
> **`status`** shows a line `host-files ws=<ws> pnpm=<bytes> uv=<bytes> cargo=<bytes> path=<path>` for each workspace that has any, with `>` before a size that was not added up within `HOST_FILES_COUNT_TIMEOUT_MS`, and a line `host-files left path=<path>` for what could not be deleted. `--json` has them as `host_files`.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify host files with the real tools in a loopback mount: after an install through `kleya space exec`, `node_modules/` and `.venv` lead to the directory of the workspace, and the snapshot of the workspace has no trace of them. A new install brings back what was deleted, for pnpm also after `node_modules/` was removed.
> - Verify that a choice wins for each tool: a setting in the project, in a nested project, in the configuration of the user and in the environment of the caller, and that another entry in `preview-features` stays in force. An `exec` inside another one behaves like a single one.
> - Verify what the look does not see: an option on the command line wins for each tool, with a pnpm of at least 12.8, and a file that is added while a shell is open counts from the next `exec` on.
> - Verify in a real mount that a build whose script starts Cargo for its own workspace comes to its end, and that stderr names the script. More directories or build scripts than `exec` looks at are said, for each tool.
> - Verify hostile projects: a settings file that is a pipe, a link to `/dev/zero` or not valid, a file `.git` in the workspace that names a repository with `core.fsmonitor`, a `uv` in the workspace with a relative directory in `PATH`. `exec` starts none of them, does not hang, and starts its program.
> - Verify versions with a fake `uv` that reports 0.11.21, 0.11.24, 0.11.25 and nothing at all, and with two in `PATH` of which the second is too old.
> - Verify each `HOST_FILES_*` limit at one below, at and one above it, with a paused clock for the times.
> - Verify the lifetime: no host files are left after each way to end a mount, after a release, a takeover and a start following a crash. A refresh of the grant and a teardown that stops at step 1, 3 or 4 keep them.
> - Verify deletions against links: one in the place of each part of the path, one inside the directory to a file and to a directory outside, and one that is put in place while the deletion runs. Nothing outside is changed. Directories without write access are deleted, and a program that writes during the unmount leaves nothing that another user can read.
> - Verify that a file in `.pnpm-store/` of a workspace is in no snapshot.
> - Verify that `git status` does not show a `.venv` that is a link, with `.venv/` in `.gitignore`.

### `.specs/spaces/README.md` → page index (Add)

> | [`specs/09-host-files.md`](specs/09-host-files.md) | Installed packages and build files outside the mount: settings, links, trust, and lifetime |

---

## Type changes

Fragment for [`.specs/spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json). `HostFilesConfig` and `HostFilesStatus` are new. The other entries have only the property that is added to an existing definition; everything else in them stays.

```json
{
  "$defs": {
    "HostFilesTool": { "enum": ["pnpm", "uv", "cargo"] },
    "HostFilesConfig": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "disabled": {
          "type": "array",
          "uniqueItems": true,
          "maxItems": 3,
          "items": { "$ref": "#/$defs/HostFilesTool" }
        }
      }
    },
    "HostFilesStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["workspace", "path", "bytes", "complete"],
      "properties": {
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "path": { "type": "string", "pattern": "^/", "maxLength": 4096 },
        "left": { "type": "boolean", "default": false, "description": "Whether this is what a deletion could not remove." },
        "bytes": {
          "type": "object",
          "propertyNames": { "$ref": "#/$defs/HostFilesTool" },
          "additionalProperties": { "type": "integer", "minimum": 0 }
        },
        "complete": { "type": "boolean", "description": "False if the sizes are lower bounds." }
      }
    },
    "SpaceConfig": {
      "$comment": "New property.",
      "properties": { "host_files": { "$ref": "#/$defs/HostFilesConfig" } }
    },
    "SpaceIpcRequest": {
      "$comment": "The variant exec-env gains host_files, false if absent, so that a caller that does not know it gets no directory. The variant clean-host-files is new and is answered with ok, or with error and code io.",
      "oneOf": [
        {
          "properties": {
            "kind": { "const": "exec-env" },
            "host_files": { "type": "boolean", "default": false }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "clean-host-files" }
          }
        }
      ]
    },
    "SpaceIpcResponse": {
      "$comment": "New optional properties of the variants exec-env, status and unmounted.",
      "oneOf": [
        {
          "properties": {
            "kind": { "const": "exec-env" },
            "host_files": {
              "type": "object",
              "additionalProperties": false,
              "required": ["tools"],
              "description": "Absent if not asked for, or if this host does not hold the workspace. With an error there is no path and tools is empty.",
              "properties": {
                "path": { "type": "string", "pattern": "^/", "maxLength": 4096 },
                "created": { "type": "boolean", "description": "Whether this request has created the directory." },
                "error": { "type": "string", "minLength": 1, "maxLength": 256 },
                "tools": { "type": "array", "uniqueItems": true, "description": "The tools that the Space has not disabled.", "items": { "$ref": "#/$defs/HostFilesTool" } }
              }
            }
          }
        },
        {
          "properties": {
            "kind": { "const": "status" },
            "host_files": { "type": "array", "items": { "$ref": "#/$defs/HostFilesStatus" } }
          }
        },
        {
          "properties": {
            "kind": { "const": "unmounted" },
            "host_files_left": {
              "type": "string",
              "pattern": "^/",
              "maxLength": 4096,
              "description": "Directory of the Space in which host files are left that could not be deleted."
            }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

### Measurements

Tried on 2026-12-26 on one Node (16 Graviton cores, Amazon Linux 2023), with a project of one or two packages and stores in a temporary directory. The mount was a real Space.

| Question | Result |
|---|---|
| pnpm: which source wins? | The variable overrides `pnpm-workspace.yaml`, in 11.0.9 to 12.31.0. A hook `updateConfig` of the project wins over it. `.npmrc`, `package.json` and `npm_config_*` are not read for this |
| pnpm: options | `--store-dir` wins. `--config.virtualStoreType=project` wins in 11.23.0 to 11.29.1 and 12.8.0 to 12.31.0, and not in 12.0.0 to 12.7.0. In 11 it does not if `PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE` is set too. `--config.enableGlobalVirtualStore=false` has no effect in 11.23 to 11.29 and 12.0 |
| pnpm: lower case | `pnpm_config_virtual_store_type=project` beside the upper-case variable wins in 11.23.0, 11.29.1 and 12.31.0 and loses in 12.22.0. `pnpm_config_store_dir` loses in all |
| pnpm: since when? | `PNPM_CONFIG_VIRTUAL_STORE_TYPE` works in 11.23.0 and not in 11.22.0. `virtualStoreType` in `config.yaml` of the user works in 12.23.0 and not in 12.22.0, and the project wins over it |
| pnpm: does `CI` turn it off? | Only in 10.34.10. In 11.0.9, 11.15.1, 11.29.1, 12.0.0 and 12.31.0 it does not |
| pnpm: a global hook file? | Works in 11, not in 12.31.0, and adds `pnpmfileChecksum` to the lockfile |
| pnpm: store by default? | In a directory of the workspace above the project, `.pnpm-store`, which is not ignored and would be uploaded |
| uv: which source wins? | `UV_PREVIEW_FEATURES` replaces the list of the project. A list or `false` in the project or user file replaces that of the system file |
| uv: since when? | With the system file, 0.9.0 to 0.11.21 end with status 2, also for `uv pip list`, 0.11.22 to 0.11.24 warn and go on, and 0.11.25 to 0.14.0 use it. `UV_PREVIEW_FEATURES` ends 0.9.30 to 0.11.18 with status 2 |
| uv: what turns it off? | `--no-preview`, `--no-cache`, `UV_NO_CONFIG`, `UV_CONFIG_FILE`, and `preview-features` or `preview = false` of the project. `UV_PREVIEW=0` and `UV_NO_PREVIEW=1` do not |
| uv: `cache-dir` or `UV_CACHE_DIR` elsewhere | The environment is made there |
| An environment or `node_modules/` that is in the mount already | uv 0.11.25 and 0.14.0 delete a `.venv` with `pyvenv.cfg` and do not say so, and leave another directory with a warning. pnpm 11.29.1 and 12.31.0 warn and delete, 12.0.0 deletes without a word, and 11.23.0 ends with an error if there is no terminal. `pnpm run` does the same from 11.29.1 on |
| `pnpm dlx` and `pnpm add -g` | With only the store outside, `pnpm dlx` of 11.23 and 11.29 failed for a day after the store was deleted, also without the variables. With `PNPM_CONFIG_CACHE_DIR` beside the store it works in 11.23.0, 11.29.1, 12.0.0 and 12.31.0. A program from `pnpm add -g` is a link into the store and fails after the deletion in all four |
| When does uv keep a `.venv`? | In 0.11.25 and 0.14.0: without `pyproject.toml`, with `managed = false`, `no-cache` or `UV_NO_CACHE=1`. Settings come from the nearest directory with a `uv.toml` or `[tool.uv]` alone, and overrule those of the user one by one. `UV_NO_CONFIG=0` is the same as unset. uv ignores a file with both `preview` and `preview-features` |
| Dead links | `uv sync` and `uv run` replace them. `pnpm install` does in 11.28 and 11.29 and from 12.7 on. In 11.23 to 11.27 and 12.0 to 12.6 it says `Already up to date`, and an install after `rm -rf node_modules` works. In the mount, uv made links and replaced a dead one and a file with a path |
| A link as `node_modules/` or `.venv` | `npm install` and `npm ci` replace it by a directory. `python3 -m venv` fails, also with `--clear` |

**Cargo: which source wins?** In 1.100.1 the variable overrides `build-dir` of the project, also one from an `include`, and moves the build files away from a `target-dir` of the project or `CARGO_BUILD_TARGET_DIR`.

**Cargo: tried for part 3** on 2026-12-27, with a project without dependencies:

| Question | Result |
|---|---|
| Since when? | 1.91.0 uses the variable, 1.90.0 ignores it without a word. 1.100.1 and 1.101.0 are as 1.91.0 in all of the following, except where it says so |
| Which source wins? | `--config 'build.build-dir=…'` over the variable, and the variable over every file. `--target-dir`, `--config 'build.target-dir=…'` and `CARGO_TARGET_DIR` move only the finished programs while the variable is set |
| `include` | 1.91.0 ignores it. 1.100.1 and 1.101.0 read it, and end with an error if the file is missing. Cargo has it since 1.94 |
| What stays in `target/`? | The program, its `.d` file, `examples/`, the `.crate` of `cargo package` and lock files: 4 or 5 files in place of 44 to 47 |
| `cargo clean` | Deletes both directories, and leaves `cargo/<xx>/` empty |
| `cargo install` | A published crate is built in a temporary directory as before, by its source. One with `--path` uses the build directory of its project |
| Two builds of one project | The second one waits. Two projects with crates of the same name have a directory each |
| Two toolchains in turn | Each finds its own files again, also 1.91.0 and 1.100.1, whose layouts differ |
| The directory goes away during a build | The build ends with status 101 and `No such file or directory`. The next one works, and also takes in an edit whose time lies before the last build |
| A full disk | Status 101 with the error of the linker. The program of the build before stays in `target/` |
| A build script that starts Cargo for its own workspace with another `--target-dir` | Works without the variable. With it, all three versions wait for ever, because both lock the same build directory. Removing the variable for the inner one helps, and so does `target-dir = "target"` in the project. `build-dir = "target"` hangs too, because it counts for both. Without `-vv` the user sees only `Compiling`, because Cargo keeps what a build script prints |
| Which inner builds hang, with 1.101.0 | One in the same workspace and profile, also with `--target`, because Cargo then locks the directory of the host too. Not one with another profile, of another workspace, `cargo metadata`, `cargo tree`, or one without the variable. `/proc/locks` shows the inner Cargo waiting for the outer one, which is above it among its parents |
| `package.build` as a list | Only a nightly Cargo with `cargo-features = ["multiple-build-scripts"]` takes one |
| Ways around that, with 1.91.0 and 1.100.1 | The same `--target-dir` for both hangs with and without the variable. `CARGO_ENV_…` with `CARGO_UNSTABLE_ADVANCED_ENV` changes nothing. `CARGO_BUILD_BUILD_DIR` under `[env]` with `force = true` in a file of Cargo works, but such a file counts outside `exec` too. A program that `cargo run` or `cargo test` starts can start Cargo without a wait |
| `cargo nextest run`, and `cargo llvm-cov nextest` | Both work with 1.100.1. A test that looks for a program beside its own finds none |
| `sccache` 0.23.0 as `RUSTC_WRAPPER`, with 1.100.1 | Works. A second project takes a package from its cache, and so does a build after `cargo clean` |
| A brace in the path | All three versions end with `unexpected variable` in `build.build-dir` |

**Cargo: time in part 3**, the same command as below in a mounted test Space with 6 jobs, while others used the host, one run each. In the mount: first build 63.0 s, 2,085 files; second one with nothing to do 0.6 s; after an edit of `main.rs` 3.5 s. With host files: 52.2 s, 5 files; 0.7 s; 3.1 s. The second build copies the finished program of 29 MB again. The files outside took 641 MB.

**Cargo: time**, `cargo build -p kleya-enroll-aws` with an empty `target/`, one run each: 49.7 s in the mount, with 2,085 files there; 31.1 s with `CARGO_TARGET_DIR` outside; 31.5 s with only the build directory outside, with 5 files in the mount. The files outside took 612 MB. With `sccache`, results are shared between two workspaces as before, if the [build cache](2026-12-26-spaces_cache.md#measurements) knows the directory.

**Not tried:** macOS, and a Mac and a Node in turn. What fails with TypeScript, ES modules, bundlers, editors and containers comes from the documentation of the tools or follows from the layout. Large projects were installed only for the measurements of the build cache.

### Order of the work

1. **Directory and lifetime.** Built on 2026-12-27, without `config/uv/uv.toml`, which comes with part 2. `host_files` in the types, `exec-env`, creation, deletion and the sweep at the start in `kleya-spaced`, `status`, `scratch clean --host-files`, and `.venv` in `info/exclude`.
2. **pnpm and uv.** Built on 2026-12-27, for these two in the pages, with the lines of `exec` about packages that the next install deletes or that are gone. The look at settings and versions, the variables, `--no-host-files`, user documentation and the skill.
3. **Cargo**, by itself. Built on 2026-12-27. `CARGO_BUILD_BUILD_DIR`, the look at `.cargo/config.toml` and at build scripts, and its part of the documentation.
4. **`.pnpm-store/`**, by itself and at any time. One more entry in `DEFAULT_SPACEIGNORE_PATTERNS`, and the list in `docs/spaces.md`. It works in existing Spaces too, because `space init` stores no patterns in the manifest and each host uses its own defaults. The daemon notices at the attach that the patterns have changed, and marks each workspace that it holds, so the next snapshot leaves out what was uploaded (`use_ignore` in [`durable.rs`](../../crates/space-daemon/src/service/durable.rs)). The files stay on this host and are missing on the next one, also if a project tracks them: Git then shows them as deleted there, and `git restore` brings them back. A host with an older version goes on to upload the directory.

Nothing here needs the build cache, which comes afterwards and refers to this change. *Agents on Nodes* ([pull request 4](2026-12-26-node_agents.md)) makes shells and harnesses on a Node run through `exec`. Without it, only a command that is written with `kleya space exec` has host files there.

### Entry points

| Code | Change |
|---|---|
| [`crates/kleya-cli/src/space/exec.rs`](../../crates/kleya-cli/src/space/exec.rs) (`exec_env`) | The option, the look at settings, the variables. A module of its own beside it, with the decision as a pure function |
| [`crates/space-daemon/src/service.rs`](../../crates/space-daemon/src/service.rs) (`handle_exec_env`) | Create the directory and answer with it |
| `crates/space-daemon/src/host_files.rs` (new) | Paths, creation, renaming, deletion, sizes |
| [`crates/space-daemon/src/contributions/apply.rs`](../../crates/space-daemon/src/contributions/apply.rs) (`NEW_EXCLUDE` at 51, `create_repository`) | `.venv`, also for a repository with the earlier content |
| [`crates/space-core/src/model/records.rs`](../../crates/space-core/src/model/records.rs), [`ipc.rs`](../../crates/space-core/src/model/ipc.rs) | Types |
| [`crates/space-core/src/slices.rs`](../../crates/space-core/src/slices.rs) (`DEFAULT_SPACEIGNORE_PATTERNS` at 9) | `**/.pnpm-store/` |

`kleya` reads the settings, because only it has the environment and the `PATH` of the caller. The daemon owns the files. YAML and TOML are read with the parsers that `kleya-cli` has for its own configuration ([`config_loader.rs`](../../crates/kleya-cli/src/config_loader.rs)), so no crate gets a dependency and no boundary moves.

### Other change specs

[Node agents](2026-12-26-node_agents.md), [Cache](2026-12-26-spaces_cache.md) and [Spaces without a mount](2026-12-26-space_without_mount.md) change the paragraph **`exec`**, its synopsis or the `exec-env` messages too. What is merged later takes the merged text and adds its own part. If pages 07 or 08 do not exist yet at the merge, the links to them are left out and added with those pages.

### References

Checked on 2026-12-26: pnpm on the [global virtual store](https://pnpm.io/global-virtual-store), [settings](https://pnpm.io/settings/node-modules), [configuration](https://pnpm.io/configuring) and [`pnpm store`](https://pnpm.io/cli/store); uv on [preview features](https://docs.astral.sh/uv/concepts/preview/), [environments](https://docs.astral.sh/uv/concepts/projects/layout/) and the [cache](https://docs.astral.sh/uv/concepts/cache/); Cargo on the [build cache](https://doc.rust-lang.org/cargo/reference/build-cache.html) and [`build.build-dir`](https://doc.rust-lang.org/cargo/reference/config.html).

---

## Merge plan

1. Apply each block of [Proposed changes](#proposed-changes) to its page and set the date of every changed page.
2. Fold the `$defs` of [Type changes](#type-changes) into `canonical-types.schema.json`, merging the changed ones into their existing definitions and dropping each `$comment`.
3. Create `.specs/spaces/specs/09-host-files.md` and add it to the indexes in `.specs/spaces/README.md` and `AGENTS.md`.
4. Set the status of this document to `Merged` and add `**Merged:** <date>`.
5. Move it to `.specs/changes/merged/` and add `../` to its relative links.
6. In `.specs/README.md`, move its entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- The disk of a Node has room for the packages and build files of its workspaces, some gigabytes each.
- Nobody uses Spaces in production yet, so no switch has to keep today's layout as the default.

**Decisions**

- *pnpm and uv keep packages outside the mount.* **The owner asked for `virtualStoreType: global` and `centralized-project-envs`.** The gain is a factor of 14 to 30. That Kleya sets both by default, and only under `kleya space exec`, is how this document reads the request.
- *Cargo's build files too.* **The owner agreed that `target/` lies on the disk of the host, unencrypted.** A small build in the mount took 31.5 s in place of 49.7 s.
- *`CARGO_BUILD_BUILD_DIR`, not `CARGO_TARGET_DIR`.* **Chosen by the orchestrator of the work, as this document recommended. The owner was not asked.** It moves less than the owner agreed to: finished programs stay in the mount, encrypted. It was as fast (31.5 s and 31.1 s). Finished programs stay in `target/`, and `target-dir` of a project stays in force. Programs that look into `target/*/deps` or `target/*/build` find nothing. While it was built, one more price was found: a build script that starts Cargo for its own workspace [hangs](#measurements), which `CARGO_TARGET_DIR` would not cause. No setting avoids that and keeps finished programs in the mount, so `exec` reads the build scripts and leaves Cargo alone if one seems to do it.
- *`.pnpm-store/` is ignored.* **Chosen by the orchestrator, as this document recommended. The owner was not asked.** With host files off, pnpm puts its store into the workspace, where it was uploaded.
- *Deleted at every unmount.* **Also if the local store is kept. Chosen by the orchestrator, as this document recommended. The owner was not asked.** The files are not encrypted, and nobody may ever mount that Space again. The price is an install and a full build after the next mount.
- *A page of its own.* **Not a part of the build cache page.** The cache moves content between hosts and is optional, and this does neither.
- *Encryption is given up for these files.* **The price of the speed.** The owner agreed to it for `target/`. For packages it follows from the two settings that the owner asked for, and was not a question of its own. The mount encrypts what it holds, and what is slow is writing into the mount.
- *A choice that the look cannot see is overridden.* **Only a file that is made later, or that is not tracked and lies below the start directory.** To close this gap for pnpm and Cargo, Kleya would have to write into the project or put a program of its own before theirs.
- *Before the build cache.* **It saves more, and the cache needs to know where `target/` is.**

**Open questions**

- *Does it hold on macOS, and when a Mac and a Node take turns?* Neither was tried. **Recommended:** try both before pull request 2 is merged, and leave a tool off on macOS if it fails there.
- *Are the choices that nobody was asked about right?* These are a store for each workspace, which downloads packages once more for each, no limit on the disk space, and the names `--no-host-files`, `KLEYA_HOST_DIR` and `scratch clean --host-files`. **Recommended:** yes to all. The first one keeps workspaces from running what others have built, and the size is shown.
- *Is it enough that only the build files of Cargo move?* The owner agreed to `target/` as a whole. **Recommended:** yes. The rest was 5 files in the measured build, scripts find programs where they expect them, and they stay encrypted. The build script that hangs speaks against it, but few projects have one, `exec` recognizes the usual forms and names on Linux a build that hangs all the same, and it can be changed.
- *Is an old uv that `exec` cannot see acceptable?* A project whose `.venv` has uv before 0.11.22, released on 2026-06-18, fails when it runs that one. **Recommended:** yes, with the error and the way out in `docs/troubleshooting.md`. The way without this risk is to leave uv off until a project asks for it, and gives up the gain for nearly all of them.

# Change: Keep installed packages and build files outside the mount

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to cli and testing

Programs under `kleya space exec` will keep the files that pnpm and uv install, and the intermediate build files of Cargo, in a directory on the disk of the host. The workspace will hold links to the packages, and `target/` the finished programs. An install then takes seconds and not minutes. Kleya sets this up below the settings of the project and the user, so whatever they choose wins. The directory belongs to one workspace on one host, is never uploaded, and is deleted when the Space is unmounted. Its files are not encrypted, unlike those in the mount. `.pnpm-store/` will be ignored in every workspace.

The owner has accepted that pnpm, uv and Cargo keep these files on the host, and that `target/` lies there unencrypted. The [Decisions](#assumptions-and-open-questions) name what was chosen without asking the owner, and the open questions what is still to be confirmed.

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
> ├── cargo/<hash>/         # intermediate files of one Cargo workspace
> └── config/uv/uv.toml     # written by kleya-spaced
> ```
>
> - `kleya-spaced` creates it for the first `exec-env` of a mounted, leased workspace. It refuses a path that is a link or belongs to another user, and one inside a mounted Space. `exec` then sets no variables and says why.
> - The store and what is installed from it are on one file system, so tools make hard links and store each file once.
> - **One directory for each workspace.** pnpm and uv reuse what an install script has built. With a common directory, a script in one workspace could change what another one runs. A new workspace therefore downloads its packages again, which takes seconds.
> - `exec` exports the path as `KLEYA_HOST_DIR`. A project can put other files there, such as an environment of `python -m venv`.
>
> ---
>
> ## Settings of the tools
>
> | Tool | What `exec` sets | Needed version | Older versions |
> |---|---|---|---|
> | uv | `XDG_CONFIG_DIRS`, with `config/` of the directory added at the end | 0.11.25 | `exec` sets nothing |
> | pnpm | `PNPM_CONFIG_VIRTUAL_STORE_TYPE=global`, `PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE=true`, `PNPM_CONFIG_STORE_DIR` | 11.23, and with the second variable 11.0 | pnpm 10 and 9 ignore all three and install into the mount as before |
> | Cargo | `CARGO_BUILD_BUILD_DIR`, ending in `cargo/{workspace-path-hash}` | 1.91 | Ignore it and build in `target/` as before |
>
> A variable that the caller has set stays as it is, and `exec` then sets none of that tool. An `exec` inside another one replaces what the outer one has set, which it finds in `KLEYA_HOST_VARIABLES`.
>
> **uv.** The file has `preview-features = ["centralized-project-envs"]` and `cache-dir`. uv reads it as the configuration of the system, which ranks below that of the user, of the project, of variables and of options. If one of them has `preview-features`, that list counts alone and unchanged. The environment is then a directory in the mount again, unless the list names `centralized-project-envs` too.
>
> - `XDG_CONFIG_DIRS` keeps its value, or gets `/etc/xdg` first if it had none, so other programs find what they found before.
> - uv reads only the first system configuration that it finds. If the host has one, in a directory of `XDG_CONFIG_DIRS` or at `/etc/uv/uv.toml`, `exec` leaves uv alone.
> - uv before 0.11.22 ends with an error at a file that has `preview-features`. So `exec` asks the `uv` on `PATH` for its version, and leaves uv alone if it is older than 0.11.25, missing or silent.
>
> **pnpm.** Its variables override the file of the project, and only pnpm 12.23 and later read this setting from the configuration of the user. So `exec` looks first, and sets nothing for pnpm if one of these files has `virtualStoreType`, `enableGlobalVirtualStore`, `globalVirtualStoreDir`, `virtualStoreDir` or `storeDir`, or cannot be read:
>
> - each `pnpm-workspace.yaml` that Git tracks in the workspace,
> - each one in the start directory and the directories above it, up to the workspace,
> - `config.yaml` of the user.
>
> All these files then decide by themselves. A choice that is made while a shell is open counts from the next `exec` on. More than `HOST_FILES_PROJECT_FILES_MAX` files count as a choice.
>
> A `CI` variable changes nothing for pnpm 11 and 12, and `exec` does not look at it. pnpm 10 turns its global store off if it is set.
>
> **Cargo.** Only the build directory moves. Finished programs, libraries and documentation stay in `target/`, where scripts look for them. `target-dir` in a `.cargo/config.toml`, `CARGO_TARGET_DIR` and `--target-dir` go on to say where those go. `exec` looks at each `.cargo/config.toml` as it does for pnpm, at that of the user, and at `CARGO_TARGET_DIR`. If one sets a build directory, or the variable is there, it sets nothing for Cargo.
>
> **Switching it off:**
>
> | For | How |
> |---|---|
> | One command or shell | `kleya space exec --no-host-files` |
> | A project | pnpm: `virtualStoreType: project` in `pnpm-workspace.yaml`. uv: `preview-features` under `[tool.uv]`, `[]` if nothing else is wanted. Cargo: `build-dir = "target"` under `[build]` in `.cargo/config.toml` |
> | A Space | `host_files.disabled` in its [`SpaceConfig`](01-domain-model.md#entities), with the names of the tools. A Node gets it with its next grant |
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
> | The files are gone and the links are left, for example after an unmount that has kept the local store | `Cannot find module`, or `.venv/bin/python: no such file` | The same. Both tools replace dead links, `uv run` also by itself, `pnpm run` not |
> | `uv cache clean` or `uv cache prune` | The same for `.venv`. Both commands delete all environments | `uv sync` or `uv run` |
> | `pnpm store prune` | Nothing. pnpm keeps what registered projects use. While the Space is not mounted, pnpm 12 finds no project and deletes everything | `pnpm install` |
> | An older `node_modules/` or `.venv` in the mount | The next install says that it makes it anew, and deletes the old one, which takes a while for many files. What a user has put into it is gone | |
> | An older `target/` | The first build compiles everything. The old files stay and take space | Delete `target/` |
> | A tool that starts outside `exec` meets a dead link | uv without the setting ends with `File exists` | Delete `.venv` |
>
> If a link cannot be made, uv writes a file `.venv` with the path. The mount supports links, so this does not happen there. uv replaces such a file by a link when it can.
>
> `.venv/` in a `.gitignore` covers directories and not a link, so Git would offer `.venv` for a commit. `info/exclude` of `repo/.git` therefore [names it](02-namespace-and-vcs.md#directory-layout-and-slice-routing).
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
> | uv | An editor that is not started through `exec` follows `.venv` as usual, but its own `uv sync` puts the environment back into the mount | Start it through `exec` |
> | uv | `--active` and `UV_PROJECT_ENVIRONMENT` name an environment themselves, and uv puts it there. With `--no-cache` it is in the mount | Name a path below `KLEYA_HOST_DIR` |
> | Cargo | Scripts that read `target/*/deps`, `target/*/build` or `OUT_DIR` by path, and tests that look for a program beside their own | `CARGO_BIN_EXE_<name>`, or `build-dir = "target"` |
>
> **What stays slow.** npm and pip can only write into the project. A project can change to pnpm or uv, install in a copy on the local disk, or make its environment with `python -m venv "$KLEYA_HOST_DIR/venv"`. Kleya does not put a link in the place of `node_modules/` or `.venv`: npm replaces it by a directory, and `python -m venv` refuses it.
>
> ---
>
> ## Trust and secrecy
>
> **Not encrypted.** Everything in the directory is readable on the disk: packages, also those from private registries, and with Cargo the compiled code of the workspace. In the mount, ignored files are encrypted, with a key that exists only in memory.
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
> **Between workspaces.** The directories keep one workspace from using by accident what another has installed. They do not stop a hostile program: it runs as the same user and can write to every workspace that this host holds, in the mount and outside. A workspace that must not be influenced belongs on a Node of its own. The rules of the [build cache](07-build-cache.md#trust) are not touched, because nothing from here is uploaded and nothing from another host is put here.
>
> ---
>
> ## Lifetime and disk space
>
> | Event | What `kleya-spaced` deletes |
> |---|---|
> | `unmount`, with every option, `daemon stop`, a termination signal | The directories of the Space |
> | The grant ends or is revoked | The same, once the Space is no longer mounted |
> | A new grant before the old one ends | Nothing. If it leaves a workspace out, the directory stays until the workspace leaves the lease list |
> | `ws release`, a takeover by another host, an attach that replaces the content of the workspace | The directory of this workspace |
> | Start of the daemon, after a crash or a restart of the host | What is left of the Space |
>
> A directory is renamed to `.deleted-<random>` beside it and then removed, so that a new one can be used at once. Programs that still run find their files missing. An error is logged, changes no exit code, and is tried again at the next start. If no daemon of the Space starts again, for example after a crash of a laptop, the files stay until the user deletes them.
>
> There is no limit, because no tool can work with a part of its files. `kleya space status` shows the size for each workspace and tool. `exec` warns on stderr if the volume has less free than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation), and `kleya space scratch clean <space> --host-files` deletes the directories without an unmount.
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
> - uv calls `centralized-project-envs` a preview, and pnpm calls its global store experimental. Both can change with a release. The limits above were found by trying versions, up to uv 0.14.0 and pnpm 12.31.0.
> - A project states its choice in files that Git tracks, or in the directory where a program starts.
>
> **Decisions**
>
> - *A file for uv, not `UV_PREVIEW_FEATURES`.* **The variable replaces the list of the project.** Its other features would be lost without a word. The file is below everything else.
> - *Variables for pnpm, after a look.* **pnpm 11 has no place below the project for this setting.** A pnpm hook file could decide at each install, but pnpm notes its hash in the lockfile of the project.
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
> | `HOST_FILES_PROJECT_FILES_MAX` | `256` | Settings files of projects that `kleya space exec` reads for each tool |
> | `HOST_FILES_SETTINGS_BYTES_MAX` | `1_048_576` | Largest settings file that it reads (1 MiB). A larger one counts as a choice of the project |
> | `HOST_FILES_TOOL_TIMEOUT_MS` | `2_000` | Longest wait for `uv --version` and for `git ls-files` |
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

> Its `info/exclude` has the patterns `._*` and `.venv`. The second one is for the [link that uv makes](09-host-files.md#links-in-the-workspace), which a `.gitignore` with `.venv/` does not cover. A mount adds a missing pattern to a repository that is there already.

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

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Add)

> - **Settings of tools.** `kleya space exec` also adds the variables with which pnpm, uv and Cargo use [host files](09-host-files.md#settings-of-the-tools). They hold paths and no secret.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Add)

> After the last step the daemon deletes the [host files](09-host-files.md#lifetime-and-disk-space) of the Space, whether the local store is deleted or retained. If step 1 fails and the Space stays mounted, they stay too. They are no reason to retain a store and are not reported as unflushed.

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
> kleya space exec --ws <ws> <name> -- <program> [arg...]
> ```

Becomes:

> ```text
> kleya space exec --ws <ws> [--no-host-files] <name> -- <program> [arg...]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

At the end of the paragraph **`exec`**:

> The program gets the settings for [host files](09-host-files.md), unless `--no-host-files` is given. When the directory of a workspace is created, stderr names it once and says that it is not encrypted.

As new paragraphs:

> **`scratch clean --host-files`** deletes the [host files](09-host-files.md) of all workspaces of the Space on this host, and nothing in the mount. It asks no question, because everything can be made again. It needs a running daemon.
>
> **`status`** shows a line `host-files ws=<ws> pnpm=<bytes> uv=<bytes> cargo=<bytes> path=<path>` for each workspace that has any, with `>` before a size that was not added up in time. `--json` has them as `host_files`.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify host files with the real tools in a loopback mount: after an install through `kleya space exec`, `node_modules/` and `.venv` lead to the directory of the workspace, and the snapshot of the workspace has no trace of them. An install repairs links whose target was deleted.
> - Verify that a choice wins for each tool: a setting in the project, in a nested project, in the configuration of the user and in the environment of the caller, and that another entry in `preview-features` stays in force. An `exec` inside another one behaves like a single one.
> - Verify versions with a fake `uv` that reports 0.11.21, 0.11.24, 0.11.25 and nothing at all.
> - Verify the lifetime: no host files are left after each way to end a mount, after a release, a takeover and a start following a crash. A refresh of the grant and a failed unmount keep them. A link in the place of the directory is not followed.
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
      "$comment": "The variant exec-env gains host_files, true if absent. The variant clean-host-files is new and is answered with ok.",
      "oneOf": [
        {
          "properties": {
            "kind": { "const": "exec-env" },
            "host_files": { "type": "boolean", "default": true }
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
      "$comment": "New optional properties of the variants exec-env and status.",
      "oneOf": [
        {
          "properties": {
            "kind": { "const": "exec-env" },
            "host_files": {
              "type": "object",
              "additionalProperties": false,
              "required": ["path", "created", "tools"],
              "properties": {
                "path": { "type": "string", "pattern": "^/", "maxLength": 4096 },
                "created": { "type": "boolean", "description": "Whether this request has created the directory." },
                "tools": { "type": "array", "uniqueItems": true, "items": { "$ref": "#/$defs/HostFilesTool" } }
              }
            }
          }
        },
        {
          "properties": {
            "kind": { "const": "status" },
            "host_files": { "type": "array", "items": { "$ref": "#/$defs/HostFilesStatus" } }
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
| pnpm: which source wins? | The variable overrides `pnpm-workspace.yaml`, in 11.29.1 and 12.31.0 |
| pnpm: since when? | `PNPM_CONFIG_VIRTUAL_STORE_TYPE` works in 11.23.0 and not in 11.22.0. `PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE` works in 11.0.9. `virtualStoreType` in `config.yaml` of the user works in 12.23.0 and not in 12.22.0, and the project wins over it |
| pnpm: does `CI` turn it off? | Only in 10.34.10. In 11.0.9, 11.15.1, 11.29.1, 12.0.0 and 12.31.0 it does not |
| pnpm: a global hook file? | Works in 11, not in 12.31.0, and adds `pnpmfileChecksum` to the lockfile |
| pnpm: store by default? | In a directory of the workspace above the project, `.pnpm-store`, which is not ignored and would be uploaded |
| uv: which source wins? | `UV_PREVIEW_FEATURES` replaces the list of the project. A list or `false` in the project or user file replaces that of the system file |
| uv: since when? | With the system file, 0.11.0 to 0.11.21 end with status 2, 0.11.22 to 0.11.24 ignore it, and 0.11.25 to 0.14.0 use it |
| Dead links | `uv sync`, `uv run` and `pnpm install`, also with `--frozen-lockfile`, replace them. In the mount, uv made links and replaced a dead one and a file with a path |
| A link as `node_modules/` or `.venv` | `npm install` and `npm ci` replace it by a directory. `python3 -m venv` fails, also with `--clear` |

**Cargo**, `cargo build -p kleya-enroll-aws` with an empty `target/`, one run each: 49.7 s in the mount, with 2,085 files there; 31.1 s with `CARGO_TARGET_DIR` outside; 31.5 s with only the build directory outside, with 5 files in the mount. The files outside took 612 MB. With `sccache`, results are shared between two workspaces as before, if the [build cache](2026-12-26-spaces_cache.md#measurements) knows the directory.

**Not tried:** macOS, and a Mac and a Node in turn. What fails with TypeScript, ES modules, bundlers, editors and containers comes from the documentation of the tools or follows from the layout. Large projects were installed only for the measurements of the build cache.

### Order of the work

1. **Directory and lifetime.** `host_files` in the types, `exec-env`, creation, deletion and the sweep at the start in `kleya-spaced`, `status`, `scratch clean --host-files`, and `.venv` in `info/exclude`.
2. **pnpm and uv.** The look at settings and versions, the variables, `--no-host-files`, user documentation and the skill.
3. **Cargo**, by itself. `CARGO_BUILD_BUILD_DIR`, the look at `.cargo/config.toml`, and its part of the documentation.
4. **`.pnpm-store/`**, by itself and at any time. One more entry in `DEFAULT_SPACEIGNORE_PATTERNS`, and the list in `docs/spaces.md`. It works in existing Spaces too, because `space init` stores no patterns in the manifest and each host uses its own defaults. What was uploaded leaves the workspace's next snapshot. A host with an older version goes on to upload it.

Nothing here needs the build cache, which comes afterwards and refers to this change. *Agents on Nodes* ([pull request 4](2026-12-26-node_agents.md)) makes shells and harnesses on a Node run through `exec`. Without it, only a command that is written with `kleya space exec` has host files there.

### Entry points

| Code | Change |
|---|---|
| [`crates/kleya-cli/src/space/exec.rs`](../../crates/kleya-cli/src/space/exec.rs) (`exec_env`) | The option, the look at settings, the variables. A module of its own beside it, with the decision as a pure function |
| [`crates/space-daemon/src/service.rs`](../../crates/space-daemon/src/service.rs) (`handle_exec_env`) | Create the directory and answer with it |
| `crates/space-daemon/src/host_files.rs` (new) | Paths, creation, renaming, deletion, sizes |
| [`crates/space-core/src/model/records.rs`](../../crates/space-core/src/model/records.rs), [`ipc.rs`](../../crates/space-core/src/model/ipc.rs) | Types |
| [`crates/space-core/src/slices.rs`](../../crates/space-core/src/slices.rs) (`DEFAULT_SPACEIGNORE_PATTERNS` at 9) | `**/.pnpm-store/` |

`kleya` reads the settings, because only it has the environment and the `PATH` of the caller. The daemon owns the files. YAML and TOML are read with the parsers that `kleya-core` has.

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

- *On by default for pnpm and uv.* **The owner has decided this for programs under `kleya space exec`.** The gain is a factor of 14 to 30.
- *Cargo's build files too.* **The owner has agreed that they lie on the host unencrypted.** A small build in the mount took 31.5 s in place of 49.7 s.
- *`CARGO_BUILD_BUILD_DIR`, not `CARGO_TARGET_DIR`.* **Chosen by the orchestrator of the work, as this document recommended.** It was as fast (31.5 s and 31.1 s). Finished programs stay in `target/`, and `target-dir` of a project stays in force. Only programs that look into `target/*/deps` or `target/*/build` find nothing.
- *`.pnpm-store/` is ignored.* **Chosen by the orchestrator, as this document recommended.** With host files off, pnpm puts its store into the workspace, where it was uploaded.
- *Deleted at every unmount.* **Also if the local store is kept. Chosen by the orchestrator, as this document recommended.** The files are not encrypted, and nobody may ever mount that Space again. The price is an install and a full build after the next mount.
- *A page of its own.* **Not a part of the build cache page.** The cache moves content between hosts and is optional, and this does neither.
- *Encryption is given up for these files.* **The price of the speed.** The mount encrypts what it holds, and what is slow is writing into the mount.
- *Before the build cache.* **It saves more, and the cache needs to know where `target/` is.**

**Open questions**

- *Does it hold on macOS, and when a Mac and a Node take turns?* Neither was tried. **Recommended:** try both before pull request 2 is merged, and leave a tool off on macOS if it fails there.
- *Are the choices that nobody was asked about right?* These are a store for each workspace, which downloads packages once more for each, no limit on the disk space, and the names `--no-host-files`, `KLEYA_HOST_DIR` and `scratch clean --host-files`. **Recommended:** yes to all. The first one keeps workspaces from running what others have built, and the size is shown.

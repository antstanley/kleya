# Change: Shared cache of compiled results for Spaces

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Target:** spaces, with additions to cli and bootstrap

A Space will carry a build cache beside its files. Hosts store the compiled results that `sccache` keeps in a directory of its own. A new Node gets this directory back before its first build, which then compiles little more than the project's own code. In the [measurements](#measurements), a build of 140 s took 25.5 s with the results of the same commit. The directory lies outside the NFS mount and outside the four consistency slices, so losing the cache costs time and never work. A host uses only what was stored by hosts that it has to trust anyway. A Node that is limited to workspaces therefore warms the cache for its own workspaces only, unless the owner launches it with `--cache-write`.

---

## Motivation

`target/`, `node_modules/` and `.venv/` are Slice 4: they stay on one host and end with it. Each new Node therefore compiles every crate again, although an earlier Node of the same Space has done the same work. Nodes are meant to be short-lived, so this cost returns with each launch.

Putting `target/` into a shared slice would not help. It holds absolute paths and results for one platform, compilers need hard links and fast file creation that the mount does not give, and a member limited to one workspace could place code into the builds of all others. What can move between hosts is smaller: compiled results under a key that covers their inputs.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/07-build-cache.md` | The whole mechanism: trust, storage, restore, capture, limits, collection |
| [`00-overview.md`](../spaces/specs/00-overview.md) | Add a goal and two non-goals |
| [`01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add a name, limits, entities and a query; extend `SpaceConfig`, `SpaceGrant` and the lists of signed records and worker commands |
| [`02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Say how Slice 4 relates to the cache |
| [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add the `build-cache/` prefix, its sealed objects, the authority of its two records, and a collection step |
| [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Add `--cache-write` to what a grant allows, and the cache to what its limit decides |
| [`05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Say what a teardown and an outage do to the cache |
| [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `kleya space cache`; extend `exec`, `status`, `members`, `revoke` and `gc`; keep `recover` away from the cache |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--cache-write` and `kleya space cache`, its question and its JSON |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `cache` to the local Spaces commands |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Install `sccache` |
| [`07-error-model.md`](../07-error-model.md) | Add the exits of `gc` and `cache` |
| [`08-testing.md`](../08-testing.md) | Add coverage of the cache |
| [`spaces/README.md`](../spaces/README.md) | Index the new page |
| [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md). [`AGENTS.md`](../../AGENTS.md) lists the new page.

---

## Proposed changes

### `.specs/spaces/specs/07-build-cache.md` → new page (Add)

> # 07 — Build Cache
>
> **Status:** Draft · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Scope:** spaces
>
> **Read first:** [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md) and [`04-mesh-and-credentials.md`](04-mesh-and-credentials.md).
>
> The build cache lets a host start with the compiled results that other hosts of the Space have already built. It is not part of the mounted tree and is no consistency slice. No lease, root or snapshot names anything in it. Deleting all of it loses no work.
>
> ---
>
> ## Responsibilities
>
> 1. Restore the directory in which `sccache` keeps compiled results, before a program uses it, and store what programs add.
> 2. Use only what was stored by writers that the reading host has to trust anyway.
> 3. Bound the space that the cache takes on a host and in the bucket.
> 4. Never fail a flush, an unmount or a build because of the cache, and delay a build only while `kleya space exec` waits for a restore. A build that finds nothing in the cache compiles as it does without Kleya.
>
> ---
>
> ## What is cached
>
> The build cache is the local disk cache of [`sccache`](#sccache), one directory `compiled` on the host.
>
> - **Platform.** Results are used only on hosts with the same platform, `<os>-<version>-<arch>`, for example `linux-amzn2023-aarch64`. It comes from `ID` and `VERSION_ID` of `/etc/os-release` or the major version of macOS, in lowercase and with `-` for every character that `PlatformName` does not have. It stands for the C library and the system libraries, which `sccache` does not put into its keys completely. On a system without `VERSION_ID` the cache is `off`.
> - **Entries.** Each file is complete by itself: `sccache` compiles what it does not find. So a restore can put the files of several hosts together. An **entry** is a file at `<x>/<y>/<name>` in the directory. Everything else there, such as `preprocessor/` and unfinished files whose names begin with `.sccachetmp`, is neither stored nor restored.
>
> Not cached are `target/`, incremental compilation directories, installed packages and what package managers download.
>
> ---
>
> ## What a new host starts with
>
> | The new Node | `compiled` |
> |---|---|
> | Is the first one of the Space | Nothing, unless the owner's machine has the same platform and the owner builds there with `kleya space exec` |
> | Gets a workspace that an earlier Node had, such as `main`, the default of `kleya launch --space` | What the earlier Nodes of this workspace and cache writers have stored |
> | Gets a workspace that no Node had | What cache writers have stored |
>
> So Nodes that take turns on one workspace start warm without further steps, and a Node for another workspace does so only if a [cache writer](#trust) with its platform has built before. The owner makes one like this, with a workspace of its own in which only reviewed code is checked out:
>
> ```text
> kleya launch --space work --ws warm --cache-write --connect
> # in the shell: check out the reviewed branch, build and install, and then
> kleya space cache save work
> ```
>
> The Node can be terminated afterwards. This is repeated when the toolchain, a build profile or a dependency has changed, and at the latest after `BUILD_CACHE_RETENTION_SECONDS`, because what limited Nodes store does not keep the entries of a cache writer alive.
>
> **Only programs under `kleya space exec` use the cache**, on every host. A build in an ordinary shell in the mount neither reads nor fills it. See [Environment of programs](#environment-of-programs).
>
> **What stays slow.** The cache saves compilation and nothing else. Dependencies are downloaded and installed anew on each host. Build files, and packages that pnpm and uv install, are written [outside the mount](09-host-files.md).
>
> ---
>
> ## Trust
>
> Every cached entry is code that some host links or runs, `sccache` does not protect against a hostile directory, and nobody can check a compiled result against anything. So Kleya decides by the writer, and by nothing else.
>
> A **cache writer** is a member whose writer grant names no workspaces, or has `cache_write`. The owner's own mount is one.
>
> | This host | Uses what these have stored | What it stores is used by |
> |---|---|---|
> | Cache writer | Cache writers | Every host |
> | Limited writer | Cache writers, and limited writers whose grant names one of its workspaces | Limited writers and readers whose grant names one of its workspaces |
> | Reader | Cache writers, and limited writers whose grant names one of its workspaces | Nobody. It stores nothing |
>
> - **A hostile limited Node** can already change the files that the next holder of its workspace builds. Through the cache it reaches the same hosts, and no host that works on other workspaces only. But what it puts there is in no diff, and stays when the files of the workspace have been put right.
> - **A cache writer never uses an entry of a limited host,** because it would pass it on to everybody.
> - **A Node with several workspaces joins them.** What a host of one stored can reach the hosts of the others through it, as it can through the builds on that Node.
> - **Whatever runs on a cache writer can write for everybody.** That includes the install script of a package, a build script, a procedural macro and a skill that an agent follows, on the owner's own machine as well. `--cache-write` lets a Node run code of its choice on every host of the Space that builds, but it changes no branch and no artifact. It suits a Node that builds reviewed code. It does not suit a Node that runs an agent on untrusted input, nor one that takes over a workspace that such an agent has changed.
> - **A stolen grant** is of use only together with the signing key of the daemon that it names, which exists in the memory of that daemon alone. Who has taken over the daemon has the rights of its Node.
> - **Someone with only access to the bucket** can delete the cache or withhold parts of it, and cannot add to it. An old record that is stored again is refused by its time.
>
> **Rights that change.** A directory keeps the trust under which it was filled. `origin.json` names the workspaces whose limited writers can have contributed, or none if only cache writers can. Before a new grant takes effect, `kleya-spaced` compares it: if the new grant would not accept one of them, or makes a limited host a cache writer, the directory is deleted. The same happens if the file is missing or damaged. So a Node that is to warm the cache gets `--cache-write` when it is launched.
>
> **Integrity.** A record is judged as [Authority of stored records](03-sparse-storage-and-s3.md#authority-of-stored-records) says, and in addition it gives nothing if any revocation ends its grant, whatever its time. From the record, digests lead to each file: listing part, chunk. Every step is checked before a file gets its name.
>
> **After an incident.** If a member was taken over, the owner runs `kleya space revoke`, which ends its record at once. Hosts that have used its entries meanwhile may have stored them again under their own name, so the owner then runs [`kleya space cache clear`](#clearing). What has been built from a bad entry, such as a `target/` or an artifact, is not found by either.
>
> **Secrets.** Members of a Space can read all of it, and that includes the cache. Compiled results can contain what a build embeds, such as the value of `env!` or a file read with `include_str!`. That holds also for files like `.env.local`, which are never uploaded themselves. Work that must be kept apart belongs in another Space, or in one without the cache.
>
> ---
>
> ## Directory
>
> The directory is `$XDG_CACHE_HOME/kleya/spaces/<space_id>/compiled/`, by default below `~/.cache`, with mode `0700`. It belongs to the Space, so nothing from the usual directory of `sccache`, which may hold results of other projects, is ever uploaded. It is created and deleted by the [rules for host files](09-host-files.md#directory): no link is followed, and a deletion comes after a rename. Beside it is `origin.json`, a [`BuildCacheOrigin`](canonical-types.schema.json) with mode `0600`: the trust under which it was filled, the last [clear](#clearing) that this host has followed, and a random `id` for the complete directory. A directory without an `id` there is an unfinished or foreign one, and is deleted before a restore.
>
> **Not encrypted.** `sccache` reads the directory itself, so Kleya does not encrypt it, unlike everything in the local store. It holds results of the workspace's own code. `kleya-spaced` therefore deletes it when the Space is unmounted, when its grant ends, and when the daemon starts, and keeps `origin.json` without the `id`. After a crash or a power failure it stays on the disk until then. Who cannot accept that disables the cache.
>
> **Restore.** The first `exec-env` after an attach starts the restore if there is no complete directory, so a host on which nobody builds downloads nothing.
>
> 1. Read `cleared.sealed`, and then the records that this host accepts: the `BUILD_CACHE_RECORDS_MAX` newest under `records/all/` and, on a limited host or a reader, as many under `records/limited/`. Ignored are those that are older than `BUILD_CACHE_RETENTION_SECONDS` by the store's time, that name another clear than the current one, that cannot be opened or verified, or that have a state with a `captured_at` after their own `updated_at`.
> 2. Take the states for this platform, by `captured_at`, the newest first, and of them the first `BUILD_CACHE_RESTORE_STATES_MAX`. Of several files at one path the first one counts, and the restore stops adding at the size limit.
> 3. Fetch the listing parts and the packlets, `BUILD_CACHE_FETCHES_MAX` at a time, and write the files into a temporary directory beside the final one. A file that is missing or damaged is left out.
> 4. Note a new `id`, and rename the directory into place. If there was no state, it is empty.
>
> `sccache` never sees a restore that is under way, and nothing is added to a directory that it uses. A restore that would leave less than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation) free is not begun, and the cache is `failing`.
>
> **What a listing may do.** It comes from another host, so a restore refuses each path that is absolute, has an empty, `.` or `..` part, or is not that of an [entry](#what-is-cached). Files are created new, with mode `0600` and the stored modification time. A state that names more than `BUILD_CACHE_FILES_MAX` files, or more bytes than the limit of the cache, is refused as a whole.
>
> **Capture.** A host with a writer grant stores the state of its directory in its record. Once `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` have passed since the last look, it looks at the directory again:
>
> 1. Read `cleared.sealed`, and [follow it](#clearing) if it is new.
> 2. List the entries. If only modification times differ from the last state, or there is no entry at all, there is nothing to store. A file that has changed is read and hashed, and one with the same inode, size and modification time as before is not.
> 3. A file that has changed within `BUILD_CACHE_QUIET_SECONDS` is taken from the last state if that has it, and is otherwise left out until the next capture. `sccache` touches an entry whenever it uses it.
> 4. Upload the chunks that no usable packlet has, then the listing parts that have changed, and last the record. Before each packlet the capture waits for a flush that is under way, for at most `BUILD_CACHE_YIELD_SECONDS`.
>
> A capture that takes longer than `FLUSH_COMMIT_SECONDS_MAX` is given up. Without a change, a record is stored again once it is `BUILD_CACHE_RENEW_SECONDS` old, so that a host that is attached for months does not drop out. A host that could not read an existing state, because the bucket did not answer, stores nothing until a restore has succeeded, so that a nearly empty state does not become the newest.
>
> **Two hosts at the same time.** Each host has its own record, so neither overwrites the other, and a later host puts both together.
>
> **At the limit.** `sccache` removes old entries by itself. If the directory is larger than its limit all the same, the files with the latest modification times are stored. With more than `BUILD_CACHE_FILES_MAX` files nothing is stored, `status` says so, and the last stored state stays.
>
> ---
>
> ## `sccache`
>
> Kleya needs `sccache` `0.22.0` or later:
>
> | Variable | Value | Why |
> |---|---|---|
> | `RUSTC_WRAPPER` | `sccache` | Cargo compiles through it |
> | `SCCACHE_DIR`, `SCCACHE_CACHE_SIZE` | The [directory](#directory), and `max_gib` with `G` | Where the entries are, and their limit |
> | `SCCACHE_SERVER_UDS` | `sc-<id>.sock` in the runtime directory of `kleya` | Its server keeps the settings and the list of files with which it was started. Another workspace, or a directory that was restored anew, gets another server |
> | `SCCACHE_IGNORE_SERVER_IO_ERROR` | `1` | Without it a build fails if the server cannot be reached |
> | `SCCACHE_BASEDIRS` | `<mountpoint>/ws/<ws>`, the directory of the [host files](09-host-files.md#directory), also if they are switched off, and the Cargo home, with `:` between them | Workspaces with other paths share results, also those of build scripts in Cargo's build directory, which is among the host files |
> | `SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS` | `CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH` | A crate that embeds its own path is not shared between paths |
> | `SCCACHE_CACHE_PROC_MACROS` | `1` | Procedural macros are cached too. Some, such as `rustversion`, contain the path of the build directory. Compiled anew in another workspace they differ, and every crate above them is a miss |
> | `SCCACHE_ALLOW_INCREMENTAL` | `1` | `sccache` otherwise refuses a build with `CARGO_INCREMENTAL=1`. Crates that Cargo compiles incrementally are not cached. With `cache` they are, but in the measured project each rebuild after an edit took 15 % longer and added 35 MB |
>
> `<id>` is the first 8 hexadecimal characters of a `BLAKE3` hash of the Space, the workspace and the `id` in [`origin.json`](#directory). The name is shorter than that of `kleyad-streams.sock`, so it always fits into a socket address. The Cargo home is `CARGO_HOME` of the caller, or `~/.cargo`. `kleya` adds it, because the daemon does not know the environment of the caller.
>
> - **What is compiled all the same.** Programs and dynamic libraries are linked on each host. So are the crates of the workspace itself, unless the project turns incremental compilation off, as `incremental = false` under `[build]` in `.cargo/config.toml` does.
> - **What makes entries useless.** The key of a crate covers all crates below it. A change of a dependency, of its features, or of a build profile near the bottom of the tree makes everything above it a miss. Changes of the project's own code do not.
> - **Variables of Cargo.** `sccache` hashes nearly every variable whose name begins with `CARGO_`, also `CARGO_TERM_COLOR` and `CARGO_NET_RETRY`. Two builds with different ones share nothing. `exec` sets the same ones on each host, and `CARGO_TARGET_DIR` and `CARGO_BUILD_*` do not count.
> - **Procedural macros and the system.** The key of a procedural macro has the linker, but not the system libraries. The platform stands for these.
> - **Paths.** Crates that use a derive macro, and those that depend on them, are found only if the Cargo home has the same path on both hosts. That holds for hosts with the same user name, as all Nodes of one image have. `sccache` also hashes files in the order of their absolute paths, so the mountpoint has to sort on the same side of that directory on both hosts. With `~/.cargo` and `~/space` it does.
> - **Processors.** `sccache` hashes `-C target-cpu=native` as text. A build with that flag must not use the cache if the Nodes of the Space have different processors, because its programs can then end with an illegal instruction.
> - **Damaged entries** and a directory that cannot be used are misses.
>
> ---
>
> ## Environment of programs
>
> `exec-env` returns the status of the cache and its variables. `kleya space exec` adds them if
>
> - the cache is `ready`,
> - `sccache` is on `PATH`, and
> - the caller has set none of them. `exec` names those that it sets itself in `KLEYA_CACHE_VARIABLES`, and an `exec` inside another one replaces these.
>
> The answer has to fit into one IPC frame. The credentials of the session come first, and if the variables of the cache no longer fit, they are left out and that is logged.
>
> **Waiting.** While the cache is `restoring`, `exec` asks for `cache-status` every `EXEC_LEASE_POLL_SECONDS`, for at most `BUILD_CACHE_EXEC_WAIT_SECONDS`, and shows on stderr how much has arrived. Ctrl-C ends the command with `130`. After that time the program starts without its variables, for as long as it runs, and stderr says so. The restore goes on, and the next program has the cache.
>
> A shell or harness that `kleya launch --space --connect` or `kleya node harness --space` opens on a Node runs through `kleya space exec`, so it has the cache without a further step. `kleya node exec`, `kleya node apply`, the `--remote-job` of a launch and `kleya connect` know nothing of Spaces: a command there has the cache if it is written as `kleya space exec --ws <ws> <name> -- <program>`.
>
> ---
>
> ## Storage
>
> ```text
> build-cache/
> ├── cleared.sealed                        # SealedEnvelope<BuildCacheClear>
> ├── records/all/<endpoint_mac>.sealed     # SealedEnvelope<BuildCacheRecord> of a cache writer
> ├── records/limited/<endpoint_mac>.sealed # The same of a writer that is limited to workspaces
> ├── listings/<blake3>.list                # Immutable sealed BuildCacheListing parts
> └── packlets/<blake3>.spack               # Immutable chunk bundles, in the format of packlets/
> ```
>
> - **One record for each host.** A host replaces only its own [`BuildCacheRecord`](canonical-types.schema.json), so hosts never compete for an object and no write needs a condition. The record has the [`BuildCacheState`](canonical-types.schema.json) of the host, with its listing parts and all packlets that these need. It is signed with the record tag `build-cache-record`. A record above `BUILD_CACHE_RECORD_BYTES_MAX` is neither written nor read.
> - **Two places.** A record counts only in the place that its grant calls for. However many limited Nodes there are, they push no cache writer out of the newest records that a host reads.
> - **Listing.** A [`BuildCacheListing`](canonical-types.schema.json) has the path, size, modification time and content of files. Files of up to `INLINE_FILE_BYTES_MAX` are inside it and larger ones name chunks. A state has the smallest power of two of parts that gives each `BUILD_CACHE_PART_FILES` files on average, and the first bits of the `BLAKE3` hash of its path decide where a file goes. So a new file changes one part, and a part that has not changed is named again. A part is framed, sealed and named by its digest like a `.snap` object. If one is larger than `BUILD_CACHE_PART_BYTES_MAX`, the state is not stored.
> - **Chunks.** Chunking, sealing and key generations are those of the Space. Packlets of the cache lie under their own prefix. They take no place in `PACKLET_INDEX_ENTRIES_MAX`, and discovery, recovery and collection of the Space's data never read them.
> - **Naming packlets again.** A state can name packlets of the host's last record and of the states that the directory was restored from, if a listing of the prefix in the same capture still shows them and the host has not found them damaged. So a Node that was restored uploads only what it adds. If less than half of the bytes in the packlets of a state is still needed, or if there would be more than `BUILD_CACHE_PACKLETS_MAX`, the capture uploads all chunks of the state anew.
> - **Peers** are not asked for cached content.
>
> ---
>
> ## Limits and collection
>
> | Where | Limit | When it is reached |
> |---|---|---|
> | The directory on a host | `build_cache.max_gib`, default `BUILD_CACHE_GIB_DEFAULT` | See [Directory](#directory) |
> | Bucket | `build_cache.bucket_max_gib`, default `BUILD_CACHE_BUCKET_GIB_DEFAULT` | `kleya space gc` drops the oldest records |
> | Age | `BUILD_CACHE_RETENTION_SECONDS` | Readers ignore the record, and `kleya space gc` deletes it |
>
> `kleya space gc` treats the cache after it has finished with the data of the Space and while it still holds the Git lock:
>
> 1. List `build-cache/`. Drop each record that readers ignore because of its age, a clear or a revocation, and each that cannot be verified and is older than `GC_RETENTION_SECONDS`.
> 2. Go through the records from the newest to the oldest, those of cache writers first, and add up the sizes of the packlets that no earlier one names, as the listing of the bucket has them. Drop the records from the first one on that exceeds the limit.
> 3. Delete the dropped records, then each listing part and packlet that no remaining record names and that is older than `GC_RETENTION_SECONDS`.
>
> The pass reads no listing part. It may delete a packlet that a host is about to name again. A restore then goes on without its chunks as if they were damaged, and that host finds the packlet gone at its next capture and stores the chunks anew. An error ends only this pass. It is reported, the result for the Space's data stands, and the command exits `1`. An unreadable record in the cache never stops the collection of the Space's data. Nothing else deletes from the bucket, so a Space whose owner never runs `gc` keeps all of its cache.
>
> ### Clearing
>
> `kleya space cache clear` stores a root-signed [`BuildCacheClear`](canonical-types.schema.json) with the store's time, record tag `build-cache-clear`, and then deletes all records. The write is conditional on the object that was read before, and a clear that is not later than that one is refused.
>
> Each record names the clear that its host has followed, and counts only if that is the current one. A host reads the object before each restore and at each look at its directory, so an attached host sees a clear within `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS`. It then empties its directory, gives it a new `id` and notes the clear in `origin.json`, before it stores or restores anything else. Of two clears the later one counts, and a host keeps to the latest that it has seen, also if the bucket has an older one or none. Programs that use a directory while it is emptied can fail.
>
> Someone who can delete objects can hide a clear from a host that has not seen it. As after any revocation, the access of the former member to the bucket has to be ended first.
>
> ---
>
> ## Failures
>
> | Event | Result |
> |---|---|
> | Bucket not reachable | A directory that is there goes on working. A restore fails after `BUILD_CACHE_RESTORE_STALL_SECONDS` without a byte, the cache is `failing`, and programs start without it. The first `exec` after another `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` tries again, so that not each one waits. Captures wait |
> | Cache deleted or damaged in the bucket | A restore gives fewer files, or none. The next captures of attached hosts store what they have again |
> | The daemon ends or the grant ends | The directory is gone. Programs that still run go on, and `sccache` compiles |
> | A spot instance is taken away | What was not captured is lost, at most the last `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` and the time of one capture |
> | Disk below the reserve | Nothing is restored or captured, and the cache is `failing` |
> | Two platforms, one record | Not possible: a host has one platform, and a state names it |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The key of `sccache` covers the compiler, its arguments, the sources and the variables that a crate reads. A build script or procedural macro that reads something else can get a stale result, as with a local `sccache`.
> - The directory works under another path and on another host. This was tried with `sccache` 0.23.0 and two projects on one machine. `sccache` does not promise it. If it cannot use an entry, it compiles.
>
> **Decisions**
>
> - *Outside the slices.* **The cache is no fifth slice.** A slice is part of the tree and has a rule for whose edit wins. The cache has neither a path in the tree nor edits that must survive, and a separate prefix keeps its errors out of flushes, recovery and collection.
> - *Not through the mount.* **The cache is a directory of the host.** Reading 3,914 small files cold through the mount took 60 s at a round trip of 50 ms, about 15 ms each, so the 848 entries of one set of dependencies would take 13 s. The same content is some fifty reads of 8 MiB packlets.
> - *Only compiled results.* **Downloads of package managers are not cached.** On a Node, a restored store made `cargo fetch` 2.6 s faster (5.3 s to 2.7 s), `pip install` 1.4 s (11.0 s to 9.6 s), `npm ci` 1.0 s (5.0 s to 4.0 s), `uv sync` 0.1 s (2.4 s to 2.3 s), and `pnpm install` not at all (7.5 s). The registries answer almost as fast as the bucket, and most of the time goes into unpacking and copying. A restored `compiled` made the build of a Rust project with 535 packages 114 s faster. pnpm and uv would also need rules of their own, because their files depend on each other.
> - *No server for compiled results.* **`sccache` uses its own disk cache, which is restored as a directory.** A loopback HTTP endpoint would fetch single results on demand and keep them encrypted on the host. But `sccache` cannot check who answers at its address. Once the daemon has ended, another user of the host could take the port, read the token and answer with code of their choice. Giving `sccache` the bucket directly would bypass encryption, signatures and grants.
> - *Trust by writer.* **Kleya does not check entries.** Checking one would mean compiling it again.
> - *`cache_write` is a right of its own and off by default.* **The owner names the Nodes whose builds everybody runs.** `--shared-write` would do, but also gives away branches.
> - *A revocation ends the entries too.* **Records of the cache get no grace for what was stored before `revoked_at`.** Work that a member stored earlier has to stay readable, and a cache does not. Terminating a Node does not revoke it, so the entries of ordinary Nodes stay.
> - *Retention by record.* **Records expire, not entries.** This needs no list of access times in the bucket and no further request.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/00-overview.md` → Goals (Add)

> 12. Give a new host the compiled results that earlier hosts of the Space have stored, in a [build cache](07-build-cache.md) that can be lost without losing work.

### `.specs/spaces/specs/00-overview.md` → Non-goals (Add)

> - Moving `target/`, `node_modules/` or `.venv/` between hosts. The [build cache](07-build-cache.md) stores compiled results, from which `target/` is made faster.
> - Caching the downloads of package managers, or acting as a package registry or proxy.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `PlatformName` | `^[a-z0-9][a-z0-9._-]{0,63}$` | Operating system, its version and architecture |
> | `BUILD_CACHE_GIB_DEFAULT` / `MAX` | `5` / `256` | Size limit of the directory on a host, in GiB |
> | `BUILD_CACHE_BUCKET_GIB_DEFAULT` / `MAX` | `50` / `16_384` | Size limit of `build-cache/` that `gc` enforces, in GiB |
> | `BUILD_CACHE_RETENTION_SECONDS` | `2_592_000` | Age from which a record no longer counts (30 days) |
> | `BUILD_CACHE_RENEW_SECONDS` | `86_400` | Age at which an attached host stores an unchanged record again (24 h) |
> | `BUILD_CACHE_RECORDS_MAX` | `256` | Newest records that a host reads in each of the two places |
> | `BUILD_CACHE_RECORD_BYTES_MAX` | `8_388_608` | Largest record (8 MiB) |
> | `BUILD_CACHE_FILES_MAX` | `262_144` | Files in one state |
> | `BUILD_CACHE_PARTS_MAX` / `BUILD_CACHE_PART_FILES` | `64` / `4_096` | Listing parts of one state, and files in each on average |
> | `BUILD_CACHE_PART_BYTES_MAX` | `16_777_216` | Decompressed size of one listing part (16 MiB) |
> | `BUILD_CACHE_PACKLETS_MAX` | `32_768` | Packlets that one state names |
> | `BUILD_CACHE_FETCHES_MAX` | `16` | Objects that a restore reads at the same time |
> | `BUILD_CACHE_RESTORE_STATES_MAX` | `8` | States that a restore puts together |
> | `BUILD_CACHE_RESTORE_STALL_SECONDS` | `30` | Time without a byte after which a restore fails |
> | `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` | `300` | Time between two looks at the directory and at `cleared.sealed`, and from a failed restore to the next one |
> | `BUILD_CACHE_QUIET_SECONDS` | `30` | Age from which a changed file is captured |
> | `BUILD_CACHE_YIELD_SECONDS` | `60` | Longest time for which a packlet of a capture waits for a flush |
> | `BUILD_CACHE_EXEC_WAIT_SECONDS` | `300` | Longest wait of `kleya space exec` for a restore |
>
> Compile-time assertions also verify `BUILD_CACHE_PARTS_MAX * BUILD_CACHE_PART_FILES == BUILD_CACHE_FILES_MAX`, `BUILD_CACHE_QUIET_SECONDS < BUILD_CACHE_CAPTURE_INTERVAL_SECONDS`, `BUILD_CACHE_RENEW_SECONDS < BUILD_CACHE_RETENTION_SECONDS`, `GC_RETENTION_SECONDS < BUILD_CACHE_RETENTION_SECONDS`, and `BUILD_CACHE_PACKLETS_MAX * PACKLET_TARGET_BYTES >= BUILD_CACHE_GIB_MAX * 2^30`.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Modify)

Current text:

> `QuarantineRecord`, `ClaimRecord`), verifiers require

Becomes:

> `QuarantineRecord`, `ClaimRecord`, `BuildCacheRecord`), verifiers require

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

In the entry **`SpaceConfig`**, current text:

> and optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks.

Becomes:

> optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `build_cache` (`BuildCacheConfig`) that turns the cache off or sets its limits on a host and in the bucket. `AttachGrant` carries it, so a Node has the settings of the owner.

In the entry **`SpaceGrant`**, current text:

> It is covered by the root signature and never affects authorization.

Becomes:

> It is covered by the root signature and never affects authorization. An optional `cache_write` makes a writer that is limited to workspaces a [cache writer](07-build-cache.md#trust). It is part of the signed body only when it is true, and a grant for a reader never has it.

In the entry of the worker's messages, current text:

> `members`, `revoke`, and `rotate-keys`. The `member` of a `WorkerLockAuthority`

Becomes:

> `members`, `revoke`, `rotate-keys`, and `cache clear`. The `member` of a `WorkerLockAuthority`

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`BuildCacheConfig`** — `enabled` (default `true`), `max_gib` and `bucket_max_gib`.
> - **`BuildCacheRecord`** — member-signed state of the cache of one host at `build-cache/records/<all|limited>/<endpoint_mac>.sealed`. It holds `updated_at`, `cleared_at`, `author_endpoint`, `signer_public_key`, `signature`, a `grant`, which is always present, and one `BuildCacheState`.
> - **`BuildCacheState`** — what one host had in its cache: platform, `captured_at`, number and size of the files, listing parts and packlets.
> - **`BuildCacheListing`** — one part of the files of a state.
> - **`BuildCacheClear`** — root-signed end of everything that was stored in the cache before.
> - **`BuildCacheOrigin`** — `origin.json` beside the directory: the trust under which it was filled, the last clear that was followed, and the `id` of the directory once it is complete.
> - **`BuildCacheStatus`** — what a host has of the cache: state, sizes, last capture and last error. The state is `idle` until a program has asked for the cache, then `restoring`, `ready` or `failing`, and `off` if it is disabled or this host cannot use it.

### `.specs/spaces/specs/01-domain-model.md` → Required query patterns (Add)

> | Query | Access path | Where used |
> |---|---|---|
> | Find the states of the build cache | S3 `GET build-cache/cleared.sealed`, `LIST build-cache/records/`, and `GET` of the newest records | [Restore](07-build-cache.md#directory) |

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> - The [build cache](07-build-cache.md) does not change what Slice 4 is. `target/`, `node_modules/` and `.venv/` are still made on each host and never uploaded. The cache lies outside the mount and has compiled results, with which `target/` is made faster.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Chunking, Packlets and at-rest encryption (Modify)

In **Control records**, current text:

> `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize

Becomes:

> `refs/git_lock.sealed`, `quarantine/*.sealed`, `build-cache/cleared.sealed`, `build-cache/records/*/*.sealed`) serialize

At the end of **Local host disk at-rest encryption**, add:

> The directory of the [build cache](07-build-cache.md#directory) is not in the local store and is not encrypted, because `sccache` reads and writes it itself.

At the end of the entry for **`.snap` objects**, add:

> A listing part of the [build cache](07-build-cache.md#storage) (`build-cache/listings/<blake3>.list`) has the same framing around one `BuildCacheListing`, with associated data of its own.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Current text:

> ```text
> ├── snapshots/<blake3>.snap                   # Immutable encrypted Merkle trees
> └── packlets/<blake3>.spack                   # Immutable encrypted 4–16 MiB chunk bundles
> ```

Becomes:

> ```text
> ├── snapshots/<blake3>.snap                   # Immutable encrypted Merkle trees
> ├── packlets/<blake3>.spack                   # Immutable encrypted 4–16 MiB chunk bundles
> └── build-cache/                              # Can be deleted at any time (07-build-cache.md)
>     ├── cleared.sealed                        # SealedEnvelope<BuildCacheClear> (If-None-Match "*", then If-Match)
>     ├── records/all/<endpoint_mac>.sealed     # SealedEnvelope<BuildCacheRecord> of a cache writer
>     ├── records/limited/<endpoint_mac>.sealed # SealedEnvelope<BuildCacheRecord> of a limited writer
>     ├── listings/<blake3>.list                # Immutable encrypted lists of cached files
>     └── packlets/<blake3>.spack               # Immutable encrypted chunk bundles of the cache
> ```

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Authority of stored records (Add)

A row for the table of records:

> | Record | `record_time` | Grant required, and further rules |
> |---|---|---|
> | `BuildCacheRecord` | `updated_at` | Any writer. Under `records/all/` only with empty `workspaces` or `cache_write`, and under `records/limited/` only without both. In place of rule 5: none if the access record ends the grant, whatever `stored_at` is. [Trust](07-build-cache.md#trust) decides which hosts use it |

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

Current text:

> Four objects are not judged by storage time.

Becomes:

> Five objects are not judged by storage time. `BuildCacheClear` is signed by the root key, and the one with the latest `cleared_at` that a host has seen counts.

Current text:

> A `ClaimRecord` is the exception: one that fails does not count as a claim and stops nothing.

Becomes:

> Two kinds of records are exceptions, because nothing depends on them: a `ClaimRecord` that fails does not count as a claim, and a `BuildCacheRecord` that fails gives no entries. Neither stops anything.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Garbage collection (Add)

> 8. Collect the [build cache](07-build-cache.md#limits-and-collection). This happens only after steps 1 to 7 have succeeded, and its errors do not change their result. The lock is renewed as before. A dry run reports this too.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → What a grant for a Node allows (Modify)

Current text:

> It decides which records other hosts accept: leases and snapshots of the named workspaces, and claims for them.

Becomes:

> It decides which records other hosts accept: leases and snapshots of the named workspaces, and claims for them. Its entries in the [build cache](07-build-cache.md#trust) are used only by hosts that are limited to workspaces and have one of the same.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → What a grant for a Node allows (Add)

> **`--cache-write`** signs `cache_write` into a limited grant. Every host of the Space then uses the entries that the Node stores in the [build cache](07-build-cache.md#trust), so what runs on this Node can run code on all of them. Without it, only limited hosts that have one of its workspaces use them. An unlimited writer grant includes the right. A live grant covers a request with `--cache-write` only if it has the right, and a new grant without it is named on stderr like any other loss. A Node that gets or loses the right begins with an empty directory, so it is best given at the launch.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Add)

> The [build cache](07-build-cache.md) takes no part in the steps. If the grant is still live, a last capture begins together with the first step and is abandoned when the last one ends, so it adds no time. What is not captured is no reason to retain the local store and is not reported as unflushed. After the last step the directory is deleted. If that fails, it is named in the log and deleted when the daemon starts next.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Add)

> | Operation during outage | Behavior while cut off from S3 and peers | Behavior on recovery |
> |---|---|---|
> | Builds with the [build cache](07-build-cache.md) | Programs use the directory if it is there. A restore fails after `BUILD_CACHE_RESTORE_STALL_SECONDS`, and programs start without the cache | A later `kleya space exec` restores it, and captures go on |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

After the line of `kleya space exec`, add:

> ```text
> kleya space cache status <name> [--json]
> kleya space cache save <name>
> kleya space cache clear <name> [--local] [--yes]
> ```

The options of `kleya space attach` there gain `[--cache-write]`.

In the paragraph **`--shared-write`**, current text:

> `kleya space members` shows `shared-write` for a member with an unlimited writer grant, and `kleya space status` shows it for this host.

Becomes:

> `kleya space members` shows `shared-write` for a member with an unlimited writer grant, and `kleya space status` shows it for this host. Both show `cache-write` in the same way for a limited one with `--cache-write`.

At the end of the paragraph **`exec`**, add:

> The program also gets the variables of the [build cache](07-build-cache.md#environment-of-programs).

In the entry **Short-lived unmounted S3 worker mode**, current text:

> `kleya space revoke`, and `kleya space rotate-keys` spawn `kleya-spaced worker`

Becomes:

> `kleya space revoke`, `kleya space rotate-keys`, and `kleya space cache clear` spawn `kleya-spaced worker`

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Recovery (Modify)

Current text:

> It does not check `refs/claims/`, `refs/git_lock.sealed` or `grants/current.sealed`.

Becomes:

> It does not check `refs/claims/`, `refs/git_lock.sealed`, `grants/current.sealed` or `build-cache/`.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Replacing a lost access record (Modify)

Current text:

> in every kind of object that has one: sealed records, `grants/current.sealed`, `.snap` and `.spack`.

Becomes:

> in every kind of object that has one: sealed records, `grants/current.sealed`, `.snap` and `.spack`. Objects under `build-cache/` are left out: a lost generation in which only the cache was written costs nothing.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **`cache status`** prints one line for the cache on this host, and one for the bucket, which the daemon lists for this answer. If it cannot, that line has `size=unknown`:
>
> ```text
> cache state=<state> platform=<platform> files=<n> size=<bytes> limit=<bytes> last_saved=<time> last_error=<error>
> bucket size=<bytes> limit=<bytes>
> ```
>
> `--json` has one [`BuildCacheStatus`](canonical-types.schema.json), without the bucket. `kleya space status` shows one line, `cache state=<state>`, and its `--json` has the object as `build_cache`. A failing cache does not change the exit code of either.
>
> **`cache save`** captures the cache of this host now, with the files that have just changed, and returns when the record is stored. If another capture runs, it waits for that one first. The command exits `74` if the state could not be stored, also if no cache is `ready`, and `2` for a reader. It is for a Node that ends right after a build, and for one that warms the cache.
>
> **`cache clear`** [empties the cache for all hosts](07-build-cache.md#clearing). It needs the root key and works also if the Space is not mounted. It asks first, defaults to no, and exits `10` without a yes. It reads the store's time with `access-read`, signs the clear, and passes it to the worker, which answers `ok`, or `error` with code `io` if a later or equal clear is stored or the conditional write fails. Records that could not be deleted no longer count, and the next `gc` deletes them. With `--local` the command deletes the directory of this host only, asks nothing and needs an attached Space. The next `exec` restores it.
>
> **`gc`** also collects the [build cache](07-build-cache.md#limits-and-collection), and `gc-report` has the result as `build_cache`. If only that part fails, the command says so on stderr and exits `1`.
>
> **`revoke`** ends with a line on stderr that names `kleya space cache clear` if the member was a writer or is unknown, because other hosts can have taken over its entries.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

In the usage of `kleya launch`, current text:

> ```text
>              [--machine FILE] [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]
> ```

Becomes:

> ```text
>              [--machine FILE] [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write] [--cache-write]
> ```

In the usage of `kleya space` and in the list entry that repeats it, `exec|gc` becomes `exec|cache|gc`.

Current text:

> - `kleya launch` and `kleya node harness` accept `--site LABEL` only together with `--space`; without it they exit `2`.

Becomes:

> - `kleya launch` and `kleya node harness` accept `--site LABEL` and `--cache-write` only together with `--space`; without it they exit `2`. `--cache-write` lets the [build cache](spaces/specs/07-build-cache.md#trust) entries of the Node reach every host of the Space.

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Current text:

> `space unmount --discard` and `space quarantine delete` without `--yes`)

Becomes:

> `space unmount --discard`, `space quarantine delete` and `space cache clear` without `--yes`)

Current text:

> `kleya space verify-commit --json`, and `kleya update --json` emit `CliEnvelope` single-record `data` payloads

Becomes:

> `kleya space cache status --json`, `kleya space verify-commit --json`, and `kleya update --json` emit `CliEnvelope` single-record `data` payloads

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

In the row **Spaces (local)**, `exec\|gc` becomes `exec\|cache\|gc`. In the row **Spaces (remote attach)**, current text:

> `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS])`

Becomes:

> `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--cache-write]`

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, `sccache`, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`. `sccache` has a pinned version, because the [build cache of Spaces](spaces/specs/07-build-cache.md#sccache) depends on its options. If it cannot be installed, the script says so and goes on, because builds work without it.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> `kleya space gc` exits `1` when it has finished with the data of the Space and only the collection of the [build cache](spaces/specs/07-build-cache.md#limits-and-collection) failed. `kleya space cache save` and `cache clear` return `Io` (74) when the bucket cannot be reached, no cache is `ready` for `save` or, for `clear`, a later one is stored. A cache that fails in the background changes no exit code.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify who may use an entry of the build cache of Spaces, with explicit grants: every combination of cache writer, limited writer of the same, of another and of several workspaces, and reader. A record of a revoked member gives nothing, also if it was stored before the revocation, and neither does one that is expired, foreign, stored again later, in the wrong of the two places, or from before a clear.
> - Verify that the directory keeps its trust: a limited host that becomes a cache writer or gets another workspace starts with an empty one, one that gets a further workspace keeps it, and a missing or damaged `origin.json` empties it.
> - Verify restores against hostile listings: `..`, absolute paths, a path twice, paths that are not those of an entry, too many files, more bytes than the limit, and a size that its chunks do not have. A tampered record, listing part or chunk never reaches `sccache`.
> - Verify captures: a file that changes while it is read is not stored; an entry that was only touched stays in the state; a failed read of the bucket never leads to a newer, emptier state; an unchanged record is renewed; of two hosts that store at the same time, a restore gives the files of both.
> - Verify limits at one below, at, and one above each `BUILD_CACHE_*` bound, among them 257 records in each place and a ninth state, and an `exec-env` answer in which the credentials leave no room for the variables.
> - Verify `exec`: it waits for a restore and no longer than the bound, Ctrl-C ends the wait, variables of the caller win, an `exec` inside another one replaces those of the outer one and a program that ends by a signal gives `128 + signal`.
> - Verify the real `sccache` with a directory that was restored under another path: only hits for a small project with an empty build directory in another workspace, among its dependencies one like `rustversion` and a crate that uses it. A build succeeds with the directory missing, damaged and not writable, and without a server.
> - Verify that the cache takes nothing from the Space: a flush, unmount, recovery and collection have the same result with `build-cache/` missing, damaged or unreachable. After an unmount and after a start following a crash, no directory of the cache is left.

### `.specs/spaces/README.md` → page index (Add)

> | [`specs/07-build-cache.md`](specs/07-build-cache.md) | Shared compiled results: trust, directory, storage, capture, and collection |

---

## Type changes

Fragment for [`.specs/spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json). `SpaceConfig`, `SpaceGrant` and `SpaceMember` gain one property each, and the messages below replace or join the variants of the same `kind`; everything else in them stays.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "PlatformName": { "$comment": "New.", "type": "string", "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$" },
    "BuildCacheConfig": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean", "default": true },
        "max_gib": { "type": "integer", "minimum": 1, "maximum": 256, "default": 5 },
        "bucket_max_gib": { "type": "integer", "minimum": 1, "maximum": 16384, "default": 50 }
      }
    },
    "SpaceConfig": {
      "$comment": "Changed: build_cache is new. All other properties, required and the condition on key_store stay as they are.",
      "properties": { "build_cache": {"$ref": "#/$defs/BuildCacheConfig"} }
    },
    "SpaceGrant": {
      "$comment": "Changed: cache_write is new. All other properties and required stay as they are.",
      "properties": {
        "cache_write": {
          "const": true,
          "description": "Makes a limited writer a cache writer. Left out of the signed CBOR body when unset, and never set for a reader."
        }
      }
    },
    "SpaceMember": {
      "$comment": "Changed: cache_write is new and required.",
      "properties": {
        "cache_write": { "type": "boolean", "description": "Whether every host uses what this member stores in the build cache. True also with shared_write." }
      }
    },
    "BuildCacheState": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["platform", "captured_at", "files", "bytes", "parts", "packlets"],
      "properties": {
        "platform": { "$ref": "#/$defs/PlatformName" },
        "captured_at": { "type": "integer", "minimum": 0 },
        "files": { "type": "integer", "minimum": 0, "maximum": 262144 },
        "bytes": { "type": "integer", "minimum": 0, "description": "Size of the files. A reader does not rely on it." },
        "parts": {
          "type": "array",
          "minItems": 1,
          "maxItems": 64,
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
          "description": "Listing parts in the order of the hash bits that they stand for. Their number is a power of two."
        },
        "packlets": {
          "type": "array",
          "maxItems": 32768,
          "uniqueItems": true,
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
          "description": "All packlets with chunks of this state."
        }
      }
    },
    "BuildCacheRecord": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "author_endpoint", "updated_at", "cleared_at", "state", "signer_public_key", "grant", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "author_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "updated_at": { "type": "integer", "minimum": 0 },
        "cleared_at": { "type": "integer", "minimum": 0, "description": "cleared_at of the clear that the host has followed, or 0." },
        "state": { "$ref": "#/$defs/BuildCacheState" },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": { "$ref": "#/$defs/SpaceGrant" },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "BuildCacheListing": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "files"],
      "properties": {
        "version": { "const": 1 },
        "files": {
          "type": "array",
          "maxItems": 262144,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["path", "mtime", "size"],
            "properties": {
              "path": { "type": "string", "minLength": 1, "maxLength": 1024 },
              "mtime": { "type": "integer", "minimum": 0, "description": "Modification time in seconds." },
              "size": { "type": "integer", "minimum": 0 },
              "inline_b64": { "type": "string", "maxLength": 1368 },
              "chunks": { "type": "array", "minItems": 1, "items": {"$ref": "#/$defs/ChunkRef"} }
            },
            "oneOf": [{"required": ["inline_b64"]}, {"required": ["chunks"]}]
          }
        }
      }
    },
    "BuildCacheClear": {
      "$comment": "New. Signed by the root key.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "cleared_at", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "cleared_at": { "type": "integer", "minimum": 1 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "BuildCacheOrigin": {
      "$comment": "New. File origin.json beside the directory.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "workspaces", "cleared_at", "platform"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspaces": {
          "anyOf": [{"type": "null"}, {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/WorkspaceName"}}],
          "description": "Workspaces whose limited writers can have contributed, or null if only cache writers can."
        },
        "cleared_at": { "type": "integer", "minimum": 0 },
        "platform": { "$ref": "#/$defs/PlatformName" },
        "directory_id": {
          "type": "string",
          "pattern": "^[0-9a-f]{32}$",
          "description": "The id of the complete directory. Absent if there is none."
        }
      }
    },
    "BuildCacheStatus": {
      "$comment": "New. In the cache-status response, and build_cache in the status response.",
      "type": "object",
      "additionalProperties": false,
      "required": ["platform", "state", "files", "bytes", "limit_bytes"],
      "properties": {
        "platform": { "$ref": "#/$defs/PlatformName" },
        "state": { "enum": ["idle", "restoring", "ready", "failing", "off"] },
        "files": { "type": "integer", "minimum": 0 },
        "bytes": { "type": "integer", "minimum": 0 },
        "limit_bytes": { "type": "integer", "minimum": 1 },
        "restored_bytes": { "type": "integer", "minimum": 0, "description": "What has arrived. Only while restoring." },
        "restore_bytes": { "type": "integer", "minimum": 0, "description": "What the restore needs in all, once that is known." },
        "saved_at": { "type": "integer", "minimum": 0 },
        "error": { "type": "string", "minLength": 1, "maxLength": 256 }
      }
    },
    "ExecEnvCache": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["status", "env"],
      "properties": {
        "status": { "$ref": "#/$defs/BuildCacheStatus" },
        "env": { "type": "object", "additionalProperties": {"type": "string"}, "description": "Empty unless the cache is ready." }
      }
    },
    "SpaceIpcRequest": {
      "$comment": "Changed: one new variant.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "enum": ["cache-status", "cache-save", "cache-clear-local"] }
          }
        }
      ]
    },
    "SpaceIpcResponse": {
      "$comment": "Changed: exec-env gains cache, and keeps the mountpoint that Agents on Nodes adds and the host_files that Packages outside the mount adds; cache-status is new and answers all three requests. The status response gains the optional build_cache, a BuildCacheStatus.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "env", "cache"],
          "properties": {
            "kind": { "const": "exec-env" },
            "env": { "type": "object", "additionalProperties": {"type": "string"} },
            "mountpoint": { "type": "string", "pattern": "^/", "maxLength": 4096 },
            "cache": { "$ref": "#/$defs/ExecEnvCache" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "cache", "bucket_limit_bytes"],
          "properties": {
            "kind": { "const": "cache-status" },
            "bucket_bytes": {
              "type": "integer",
              "minimum": 0,
              "description": "Size of all objects under build-cache/. Only in the answer to cache-status, and absent if they could not be listed."
            },
            "bucket_limit_bytes": { "type": "integer", "minimum": 1 },
            "cache": { "$ref": "#/$defs/BuildCacheStatus" }
          }
        }
      ]
    },
    "WorkerRequest": {
      "$comment": "Changed: cache-clear is new. The root key signs the clear in kleya; the worker only stores it and deletes the records. It answers ok or error.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "clear"],
          "properties": {
            "kind": { "const": "cache-clear" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "clear": { "$ref": "#/$defs/BuildCacheClear" }
          }
        }
      ]
    },
    "BuildCacheGcReport": {
      "$comment": "New. Required property build_cache of the gc-report response.",
      "type": "object",
      "additionalProperties": false,
      "required": ["records", "listings", "packlets", "bytes"],
      "properties": {
        "records": { "type": "integer", "minimum": 0 },
        "listings": { "type": "integer", "minimum": 0 },
        "packlets": { "type": "integer", "minimum": 0 },
        "bytes": { "type": "integer", "minimum": 0, "description": "Size of what is, or with dry_run would be, deleted." },
        "error": { "type": "string", "minLength": 1 }
      }
    }
  }
}
```

---

## Implementation notes

### Measurements

[`scripts/cache-bench.sh`](../../scripts/cache-bench.sh) measured what a cache saves. Its header says how to repeat each row.

**Setup.** Measured on 2026-12-26 on one Node (`c8g.4xlarge`, 16 Graviton cores, 32 GB, 120 GB EBS root volume, Amazon Linux 2023) with a Space mounted from S3 in the same region, and nothing else running. Cargo 1.100.1, `sccache` 0.23.0, npm 11.21.3, pnpm 11.29.1, uv 0.14.0, pip 26.0.1. The projects are this repository (535 packages in `Cargo.lock`), pdf.js 5.7.284 (about 900 packages, for npm and pnpm) and the FastAPI full-stack template 0.10.0 (80 packages, for uv and pip).

- "Cold" is an empty directory of the tool. "Restored" is a directory that was packed into encrypted objects of about 8 MiB and is read back, 16 at a time, before the command starts. Its time includes the restore. The page cache was warm in both cases.
- The script wrote to no bucket. A restore read the same number of bytes from a public object in S3 in the same region, and took the content from the local disk. It left out the `BLAKE3` check, records and listings.
- Median of three runs, with the range in parentheses. Values without a range are from one or two runs of a case that takes over a minute.

**Rows 1 and 2: installs.** Seconds:

| Command | Local disk, cold | Local disk, restored | In the mount, cold | In the mount, restored |
|---|---|---|---|---|
| `cargo fetch` | 5.3 (4.7–5.4) | 2.7 (2.7–2.7) | | |
| `npm ci` | 5.0 (4.9–5.0) | 4.0 (3.8–4.0) | 123 | 123 |
| `pnpm install` | 7.5 (7.4–7.5) | 7.5 (7.4–7.5) | 263 | 263 |
| the same with `virtualStoreType: global` | | | 8.7 (8.6–8.7) | 8.8 (8.6–8.8) |
| `uv sync` | 2.4 (2.4–2.5) | 2.3 (2.3–2.3) | 35.9 (34.2–36.8) | 36.5 (35.6–38.4) |
| the same with `centralized-project-envs` | | | 2.5 (2.4–2.5) | 2.4 (2.3–2.4) |
| `pip install` | 11.0 (10.9–11.0) | 9.6 (9.4–9.7) | 58.9 (57.4–59.6) | 57.3 (54.8–57.5) |

**Row 3: `cargo build --locked` with an empty `target/`.** Seconds. In the mount only `space-daemon` with its dependencies was built, because `target/` of the whole repository has 3.5 GiB:

| `compiled` | Whole repository, local disk | `space-daemon`, local disk | `space-daemon`, in the mount |
|---|---|---|---|
| Without `sccache` | 140 | 54.6 (54.5–54.7) | 82.9 (82.4–84.2) |
| Empty | 155 | 59.9 | |
| Restored, same commit, another path | 25.5 (25.3–25.6) | 12.5 (12.4–12.7) | 37.4 (37.1–37.9) |
| The same without `SCCACHE_CACHE_PROC_MACROS` | 129 | | |
| Restored, one day older, same dependencies, 37,000 changed lines | 34.5 (34.3–34.7) | | |
| Restored, three days older, one more dependency and another build profile | 145 | | |
| Restored, nine days older, workspace restructured | 153 | | |

This repository turns incremental compilation off, so its own crates are cached as well. With `CARGO_INCREMENTAL=1`, as most projects build, `space-daemon` on the local disk took:

| `compiled` | Seconds |
|---|---|
| Without `sccache` | 59.0 (58.9–59.1) |
| Restored, `SCCACHE_ALLOW_INCREMENTAL=1` | 33.6 (33.3–33.6) |
| Restored, `SCCACHE_ALLOW_INCREMENTAL=cache` | 13.1 (13.1–13.3) |

**What each result changes:**

| # | Rule | Result | Consequence |
|---|---|---|---|
| 1 | A cache whose restored time is more than half of the cold one is not enabled by default | Cargo needs 51 % of the cold time, npm 80 %, pip 87 %, uv 96 %, pnpm 100 % | None of the five is cached. This holds for a Node beside a fast registry mirror. A host with a slow line gains more, and was not measured |
| 2 | If the restored time in the mount is more than half of the cold one, where packages are installed is settled first | It is as long as the cold one. Writing the files into the mount is nearly all of it | [Packages outside the mount](2026-12-26-packages_outside_the_mount.md) is built before this change |
| 3 | A third of the time without a cache for the same commit, half for the older one | Same commit: 18 % on the local disk and 45 % in the mount. Older: 25 % with the same dependencies, no gain after a change low in the tree | `compiled` is built. `SCCACHE_CACHE_PROC_MACROS` is added, without which another workspace gains 7 % |
| 3 | If the restore takes more than a quarter of the build, or the directory is above 10 GiB, results are fetched one by one | 0.9 s, and 0.57 GB | The directory is restored whole |
| 3 | If writing `target/` takes more than half of the time, that is solved first | 25 of 37 s with a restored cache, 28 of 83 s without | The same. It covers the build files of Cargo |
| 4 | If a rebuild is more than a tenth slower, or a day of edits adds more than 2 GiB, incremental crates are not cached | 9.86 s in place of 8.55 s, 15 % more, and 35 MB for each edit | `SCCACHE_ALLOW_INCREMENTAL` is `1`. This has a price, which a [Decision](#assumptions-and-open-questions) describes |
| 5 | Restoring all six directories that were measured takes at most half of `BUILD_CACHE_EXEC_WAIT_SECONDS` | 1.1 s for 0.91 GB | Nothing |
| 6 | Captures make a build at most a twentieth slower | 4.6 % with captures that follow each other without a pause, 4.0 % at the lowest priority. Listing 100,000 files takes 0.12 s, hashing and packing 1 GiB 1.2 s | Nothing. Upload and `FastCDC` are not in these numbers |
| 7 | The limits fit the sizes | `compiled` has 848 files and 0.57 GB, 52 packlets | `BUILD_CACHE_GIB_DEFAULT` is 5, room for nine sets of dependencies of this repository. `BUILD_CACHE_FILES_MAX` stays, and is far above what 5 GiB of such files need |

**With the build directory outside the workspace**, as [Packages outside the mount](2026-12-26-packages_outside_the_mount.md) has it: after a build of `kleya-enroll-aws` in one workspace on the local disk (34.3 s), one in another workspace had 567 hits of 567 and took 6.9 s. `SCCACHE_BASEDIRS` had the directory of each workspace outside. One run each.

**Not measured:** macOS, a host far from the bucket or the registries, a restore on a second Node, writing to the bucket, and packlets of ten real captures. After an edit with `SCCACHE_ALLOW_INCREMENTAL=1` there is nothing to capture.

### Order of the work

**Dependency.** [*Agents on Nodes*](2026-12-26-node_agents.md) carries the way into a workspace in its pull request 4: `exec` starts in the workspace, `--no-watch`, the login shell, and `kleya launch --space --connect` and `kleya node harness --space` through `kleya space exec`. PR 4 here needs it, because without it no shell or harness on a Node has the cache. The PRs before that do not. Both change the paragraph **`exec`**, the `exec-env` response and the list of tools in the bootstrap template. What is merged later takes the merged text and adds its own part.

**Built before:** [Packages outside the mount](2026-12-26-packages_outside_the_mount.md), which decides where installed packages and build files are. It takes up to 25 of the 37 seconds that a build in the mount takes with a restored cache. It does not need this change. Both change the paragraph **`exec`**, the `exec-env` response, `SpaceConfig`, `status` and the teardown. What is merged later takes the merged text as its "Current text" and adds its own part.

Each PR passes the full test suite and is useful or invisible by itself.

1. **Measurements.** Done: [`scripts/cache-bench.sh`](../../scripts/cache-bench.sh) and [the results](#measurements), from which the limits, the defaults and this document were adjusted.
2. **Types and trust in `space-core`.** Limits, records, listing codec, division into parts, `cache_write`, and two pure functions: one decides from two grants whether an entry may be used, the other from `origin.json` and a grant whether a directory may stay. Schema and unit tests.
3. **Storage in `space-daemon`.** Reading and writing records, listings and packlets under `build-cache/`, with the object-store fake; the collection pass; `cache clear`; the exceptions of `recover`.
4. **The directory.** Restore and capture, `origin.json`, `exec-env`, `cache status` and `cache save`, and `sccache` in the bootstrap template with its snapshots. It also makes `exit_code` in [`exec.rs`](../../crates/kleya-cli/src/space/exec.rs) return `128 + signal` for a program that a signal has ended. The canonical pages promise that, the code gives `1`, and *Agents on Nodes* does not change it. That fix needs nothing else from here and can go first.
5. **Owner's controls and documentation.** `--cache-write` on `launch`, `attach` and `harness`, the hint of `revoke`, user documentation and the skill.

`cache_write` exists in the types from PR 2 on, so that no signed format changes later.

### Entry points

| Code | Change |
|---|---|
| [`crates/space-core/src/model/records.rs`](../../crates/space-core/src/model/records.rs) (`SpaceConfig` at 202, `SpaceGrant` at 459) | New fields; `allows_cache_write` beside `allows_shared_write` |
| [`crates/space-core/src/model/ipc.rs`](../../crates/space-core/src/model/ipc.rs) | New requests, `cache` in `ExecEnv` |
| [`crates/space-core/src/packlet.rs`](../../crates/space-core/src/packlet.rs), [`crypto/kdf.rs:371`](../../crates/space-core/src/crypto/kdf.rs) | Packlets are reused as they are; new object keys |
| [`crates/space-daemon/src/service.rs`](../../crates/space-daemon/src/service.rs) (`handle_exec_env` at 1140) | Start of the restore, variables of the cache |
| `crates/space-daemon/src/build_cache/` (new) | `records`, `origin`, `restore`, `capture` |
| [`crates/space-daemon/src/gc.rs`](../../crates/space-daemon/src/gc.rs) (`run_gc` at 96) | The pass after `sweep` |
| [`crates/kleya-cli/src/space/exec.rs`](../../crates/kleya-cli/src/space/exec.rs) | Waiting, `PATH` lookup, `KLEYA_CACHE_VARIABLES`, exit status after a signal |
| [`crates/kleya-cli/src/space/grants.rs`](../../crates/kleya-cli/src/space/grants.rs) (`is_covered_by` at 105, `keep_grant` at 341) | `--cache-write` when a live grant is compared |
| [`setup_devbox.sh.j2`](../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) (40) | `sccache@0.23.0` with the `cargo binstall` call that installs `jj`, but without ending the script if it fails |

No crate changes its dependencies, and none of the boundaries in `AGENTS.md` moves: `kleya-cli` sees the cache only through IPC types, and the worker does everything that needs the bucket.

A Node keeps the `kleya` with which it was launched, because `kleya node update` replaces only `kleyad` and `kleya-noded`. Nodes from before PR 4 therefore set no variables of the cache, and are replaced.

### User documentation

- `docs/spaces.md`: a section "Build cache" after "Attaching Spaces to remote Nodes", with a first example of two Nodes on one workspace, a second one of a Node that warms the cache, who may write, secrets, what lies unencrypted on the host, `target-cpu=native`, and revoking and clearing after an incident. "What a Node may change", "Garbage collection" and "What stays on a host" each get a paragraph.
- `docs/configuration.md`: `build_cache` in the file of a Space, the directory in "Local files and directories". `docs/cli-reference.md`: `kleya space cache`, `--cache-write`, exit `1` of `gc`. `docs/troubleshooting.md`: no hits, a cache above its limit, and `sccache --show-stats`.
- `skills/using-kleya/SKILL.md`: builds in a Space run through a harness or `kleya space exec`, also in a remote job; when to give `--cache-write`, and that an agent does not decide that alone.

### References

Checked on 2026-12-26:

- `sccache` `0.23.0`: [Rust](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Rust.md), [local cache](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Local.md), [configuration](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Configuration.md). `SCCACHE_ALLOW_INCREMENTAL` and `SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS` are first documented in the tag `v0.20.0`.

---

## Merge plan

1. Apply each block of [Proposed changes](#proposed-changes) to its page and set the date of every changed page.
2. Fold the `$defs` of [Type changes](#type-changes) into `canonical-types.schema.json`, merging the changed ones into their existing definitions and dropping each `$comment`.
3. Create `.specs/spaces/specs/07-build-cache.md` and add it to the indexes in `.specs/spaces/README.md` and `AGENTS.md`.
4. Set the status of this document to `Merged` and add `**Merged:** <date>`.
5. Move it to `.specs/changes/merged/` and add `../` to its relative links.
6. In `.specs/README.md`, move its entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- Nodes of one Space mostly run the same image, so they share a platform name, a user name and with it the path of the cache.
- The bucket is in or near the region of the Nodes that build. A distant laptop gains less, and can disable the cache for itself in its own `SpaceConfig`, after which its grants give Nodes the same setting.
- Nobody uses Spaces in production yet, so formats change without a migration.

**Decisions**

- *One page for the mechanism.* **`07-build-cache.md` holds it, and the other pages only point there.** The cache shares formats with the Space but none of its guarantees, and a reader of the storage page should not have to separate the two.
- *A directory and no server.* **The cache is restored and captured as a whole.** The first draft had an HTTP endpoint on the loopback address for `sccache`. It is gone because another user of the host could have answered in its place, and because a slow bucket would have delayed each crate by itself.
- *Compiled results lie unencrypted on the host while it is attached.* **This is the price of the previous decision.** The mount cannot hold them, and `sccache` cannot encrypt. They have mode `0700` and are deleted at each orderly end. The working tree of a local checkout is no better protected. An owner who does not accept it disables the cache.
- *`sccache` is installed on every Node.* **The bootstrap script installs it, also without Spaces.** The script does not know whether a Space will be attached later, and an unused program changes nothing: only `kleya space exec` sets `RUSTC_WRAPPER`.
- *The environment travels through `kleya space exec`.* **Programs of a Space on a Node are started by the `kleya` that every Node already has.** The alternatives were variables in `NodeRequest::Run`, which would need a protocol change, and a file that `kleya-noded` reads, which would tie Nodes to Spaces.
- *Limited Nodes do not feed all others by default.* **A Node for a new workspace starts with what cache writers have stored, and with nothing if there is none.** This gives up part of what was asked for: the owner has to run a warming Node. Any other default would let each agent Node run code on every other one.
- *No default for cache writing.* **The owner names each Node that fills the cache for all with `--cache-write`.** A field in `BuildCacheConfig` would save the flag for a team that trusts all its Nodes. The flag is one word, and the consequence is visible where a Node is launched.
- *No caches of package managers.* **The owner has dropped those of npm, pnpm, uv, pip and Cargo.** The definitions with which a Space could name directories of its own went with them, which the owner was not asked about. With a restored store on the local disk, `cargo fetch`, `npm ci`, `pnpm install`, `uv sync` and `pip install` took between 51 % and 100 % of the time without one, and saved 2.6 s at most. `compiled` saves 114 s of 140. In the mount they saved 1.6 s of 59 s at most. A host far from the registries was not measured and could gain more. The formats have no place for a second cache, because nothing needs it. One would come with a new `version`.
- *Incremental crates are not cached.* **`SCCACHE_ALLOW_INCREMENTAL` is `1`, as this document recommended and the orchestrator of the work chose. The owner was not asked.** A project with incremental compilation then gains 43 % on a new Node in place of 78 %. With `cache`, the first build was 20 s faster and each rebuild 1.3 s slower, so it pays only below about 16 rebuilds. Owners of short-lived Nodes can turn incremental compilation off, as this repository does. That caches the own crates of the project too.
- *Build files lie outside the mount.* **[Packages outside the mount](2026-12-26-packages_outside_the_mount.md) has that decision, for which the owner was asked, and comes first.** Writing them into the mount takes longer than what the cache leaves to be compiled.

**Open questions**

- *Should `build-cache/` be collected without the owner?* Only `kleya space gc` deletes anything, so a Space whose owner never runs it grows without end. **Recommended:** keep it so for this change. `kleya space cache status` shows the size beside the limit.
- *Should a build with native CPU flags be detected?* Results for another processor fail with an illegal instruction. **Recommended:** document it, and do not add the processor to the platform name, which would split the cache of otherwise equal Nodes.

# Change: Shared dependency and build cache for Spaces

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Target:** spaces, with additions to cli and bootstrap

A Space will carry a build cache beside its files. A new Node that attaches the Space starts with the downloaded Rust, Node.js and Python packages and the compiled Rust results of earlier hosts, and rebuilds `target/`, `node_modules/` and `.venv/` from them. `kleya-spaced` restores package stores into plain directories on the host and serves compiled results from a loopback HTTP endpoint that `sccache` already speaks. Neither goes through the NFS mount. The cache lies outside the four consistency slices, so losing it costs time and never work. A host uses only entries whose writer could already decide what code it runs.

---

## Motivation

`target/`, `node_modules/` and `.venv/` are Slice 4: they stay on one host and end with it. Each new Node therefore downloads every dependency and compiles every crate again, although an earlier Node of the same Space has done the same work. Nodes are meant to be short-lived, so this cost returns with each launch.

Putting these directories into a shared slice would not help. They hold absolute paths and results for one platform, many tools need hard links or fast file creation that the mount does not give, and a member limited to one workspace could place code into the builds of all others. The parts that can move between hosts are smaller: package archives and stores, and compiled results under a key that covers their inputs.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/07-build-cache.md` | The whole mechanism: kinds of cache, trust, storage, endpoint, directories, capture, collection |
| [`00-overview.md`](../spaces/specs/00-overview.md) | Add a goal and two non-goals |
| [`01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add names, limits and entities; extend `SpaceConfig` and `SpaceGrant` |
| [`02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Say how Slice 4 relates to the cache |
| [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add the `build-cache/` prefix, the authority of its two records, and a collection step |
| [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Add `--cache-write` to what a grant allows |
| [`05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Say what a teardown and an outage do to the cache |
| [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `kleya space cache`; extend `exec`, `status` and `gc` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--cache-write` and `kleya space cache` |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `cache` to the local Spaces commands |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | Start shells and harnesses of a Space through `kleya space exec` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Install `sccache` |
| [`07-error-model.md`](../07-error-model.md) | Add the exits of `gc` and `cache` |
| [`08-testing.md`](../08-testing.md) | Add coverage of the cache |
| [`spaces/README.md`](../spaces/README.md) | Index the new page |
| [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md). [`AGENTS.md`](../../AGENTS.md) lists the new page.

---

## Proposed changes

### `07-build-cache.md` → new page (Add)

> # 07 — Build Cache
>
> **Read first:** [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md) and [`04-mesh-and-credentials.md`](04-mesh-and-credentials.md).
>
> The build cache lets a host start with the packages and compiled results that other hosts of the Space have already fetched or built. It is not part of the mounted tree and is no consistency slice. No lease, root or snapshot names anything in it. Deleting all of it loses no work.
>
> ---
>
> ## Responsibilities
>
> 1. Restore package stores into directories of the host before a program sees them, and store what programs add.
> 2. Serve compiled results by key over loopback HTTP.
> 3. Use only entries of writers that the reading host has to trust anyway.
> 4. Bound the space that the cache takes on a host and in the bucket.
> 5. Never fail or delay a flush, an unmount or a build because of the cache. A tool that finds nothing in it downloads or compiles as it does without Kleya.
>
> ---
>
> ## Kinds of cache
>
> | Kind | Content | How a tool reaches it | Read by other hosts |
> |---|---|---|---|
> | `directory` | A directory with files and links | A plain directory on the host | Restored as a whole from one stored state |
> | `objects` | Immutable values under keys that the tool computes | `GET`, `HEAD` and `PUT` on the [endpoint](#endpoint) | One key at a time, from all accepted writers |
>
> A [`BuildCacheDefinition`](canonical-types.schema.json) describes one cache: its name and kind, whether it depends on the platform, the program it `requires`, the variables that point the tool at it, which paths are kept, and its size limit. These are built in:
>
> | Name | Kind | Platform | What is kept | What each host makes from it |
> |---|---|---|---|---|
> | `compiled` | `objects` | `host` | `sccache` entries: Rust libraries and C and C++ objects | `target/`, with everything that is linked |
> | `cargo` | `directory` | `any` | `registry/index`, `registry/cache` and `git/db` of `CARGO_HOME` | `registry/src`, `git/checkouts` |
> | `npm` | `directory` | `any` | `_cacache` | `node_modules/` |
> | `pnpm` | `directory` | `host` | The store without its `links` and `projects` | `node_modules/`, and the global virtual store if the project uses it |
> | `uv` | `directory` | `host` | The cache without `environments-*`, `interpreter-*` and `builds-*` | `.venv/` |
> | `pip` | `directory` | `host` | The HTTP cache and the wheels built on the host | `.venv/` |
>
> A platform is `<os>-<version>-<arch>`, for example `linux-amzn2023-aarch64`, from `ID` and `VERSION_ID` of `/etc/os-release` or the major version of macOS. It stands for the C library and the system libraries, which none of the tools puts into its keys completely. A cache with platform `any` holds only what publishers have uploaded, so a Mac can fill it for a Linux Node.
>
> **Never cached:** `target/`, `node_modules/`, `.venv/`, incremental compilation directories, installed programs, and credentials. A virtual environment holds the absolute path of its interpreter in its scripts. A definition cannot keep a file named `credentials`, `credentials.toml`, `.npmrc`, `auth.ini`, `.netrc`, `.pypirc`, `pip.conf` or `.env*`, whatever its patterns say.
>
> **Other tools.** `SpaceConfig.build_cache.definitions` adds definitions or replaces a built-in one of the same name, for at most `BUILD_CACHE_DEFINITIONS_MAX` in all. A tool with a plain HTTP cache, such as `ccache`, uses `objects`. A tool with a relocatable download directory uses `directory`. The values of variables may contain `{dir}`, `{endpoint}`, `{token}`, `{workspace}` and `{run}`. Names of variables have to pass the same check as those of a session credential.
>
> ---
>
> ## Trust
>
> Every cached entry is code that some host will run or link. The tools do not protect against a hostile store: Cargo checks a crate when it downloads it and not when it finds it in `registry/cache`, and pnpm says that whoever can write to a store can also change the hashes in its index. So Kleya decides by the writer, and by nothing else.
>
> A **cache writer** is a member whose writer grant names no workspaces, or has `cache_write`. The owner's own mount is one.
>
> | This host | Uses entries of | Its entries are used by |
> |---|---|---|
> | Cache writer | Cache writers | Every host |
> | Limited writer | Cache writers, and hosts whose grant names one of its workspaces | Limited writers and readers whose grant names one of its workspaces |
> | Reader | Cache writers, and hosts whose grant names one of its workspaces | Nobody. It stores nothing |
>
> - A limited writer can already change the files that the next holder of its workspace builds. Sharing entries between hosts of one workspace gives it nothing new. It cannot reach a host that works on another workspace.
> - A cache writer never uses an entry of a limited one, because it would pass it on to everybody.
> - A Node with several workspaces joins them. What a host of one stored can reach the hosts of the others through it, as it can through the builds on that Node.
> - `--cache-write` makes a Node a cache writer without letting it change branches or artifacts. **It lets that Node run code of its choice on every host of the Space that builds.** It suits a Node that builds reviewed code, and not one that runs an agent on untrusted input.
> - A host whose grant changes so that it would no longer accept what its directories were filled with deletes them, and its stored index of `compiled`, before the new grant takes effect.
>
> **Integrity.** A record is judged as [Authority of stored records](03-sparse-storage-and-s3.md#authority-of-stored-records) says. From it, digests lead to each file: record, listing part, chunk. Every step is checked before a byte reaches a tool.
>
> **What this does not prevent.** A cache writer that is taken over can poison the cache until its grant ends. Entries that it stored before a revocation still count, because Nodes are revoked routinely and their entries are what the cache is for. If a cache writer was compromised, the owner runs `kleya space revoke` and then [`kleya space cache clear`](#clearing).
>
> **Secrets.** Members of a Space can read all of it, and that includes the cache. Compiled results can contain what a build embeds, such as the value of `env!` or a file read with `include_str!`. That holds also for files like `.env.local`, which are never uploaded themselves. Packages from a private registry are readable by every member. Work that must be kept apart belongs in another Space, or in one with `compiled` disabled.
>
> ---
>
> ## Storage
>
> ```text
> build-cache/
> ├── cleared.sealed                        # SealedEnvelope<BuildCacheClear>
> ├── records/<endpoint_mac>.sealed         # SealedEnvelope<BuildCacheRecord>, one for each host
> ├── listings/<blake3>.list                # Immutable sealed BuildCacheListing parts
> └── packlets/<blake3>.spack               # Immutable chunk bundles, in the format of packlets/
> ```
>
> - **One record for each host.** A host replaces only its own [`BuildCacheRecord`](canonical-types.schema.json), so hosts never compete for an object and no write needs a condition. The record names, for each cache, the listing parts of its state, and all packlets that these need.
> - **Listing.** A [`BuildCacheListing`](canonical-types.schema.json) has the path, size, mode and content of files, or the target of a link. Files of up to `INLINE_FILE_BYTES_MAX` are inside it and larger ones name chunks. For `objects`, the path is the key. The files are divided into parts by the first bits of the `BLAKE3` hash of their path, so a new file changes one part. A part is framed and sealed like a `.snap` object, and a part that has not changed is named again.
> - **Chunks.** Chunking, sealing and key generations are those of the Space. Packlets of the cache lie under their own prefix and have their own index. They take no place in `PACKLET_INDEX_ENTRIES_MAX`, and discovery, recovery and collection of the Space's data never read them. A chunk is stored once for all caches of a host. A host may name packlets of another host that it accepts, if a listing of the prefix during the same capture still shows them.
> - **Peers** are not asked for cached content.
>
> A host reads the `BUILD_CACHE_RECORDS_MAX` newest records when it attaches and every `BUILD_CACHE_REFRESH_SECONDS`, skipping those with an unchanged ETag. It ignores records older than `BUILD_CACHE_RETENTION_SECONDS` by the store's time, records that do not name the current clear, and any that it cannot open or verify.
>
> ---
>
> ## Directories
>
> The directory of a cache is `$XDG_CACHE_HOME/kleya/spaces/<space_id>/<name>/`, by default below `~/.cache`, with mode `0700`. It belongs to the Space, so nothing from the tool's usual directory, which may hold packages of other projects, is ever uploaded. It is not encrypted by Kleya, like the directory that the tool uses otherwise. Results compiled from the workspace are never put there: they stay in the encrypted local store.
>
> **Restore.** On attach, `kleya-spaced` restores each `directory` cache whose program is installed and that this host does not have yet. It takes the newest accepted state for the platform, reads its packlets whole, `BUILD_CACHE_FETCHES_MAX` at a time, writes into a temporary directory beside the final one, and renames that when every file is there. No tool ever sees a partial cache, and nothing is merged into a directory that a tool uses. Paths have to be relative and without `..`, links have to stay inside the directory, and files get mode `0644` or `0755`. If a file is missing or damaged, the next newest state is tried, `BUILD_CACHE_RESTORE_CANDIDATES` in all. Without any, the directory starts empty. A restore that would leave less than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation) is not begun.
>
> **Links.** Only relative links that stay inside the directory are stored, such as those that uv makes between its buckets. Any other link is left out.
>
> **Capture.** `kleya-spaced` stores the state of the caches in its record. It looks at a directory once `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` have passed since the last capture, and stores it if it has changed and nothing in it has changed for `BUILD_CACHE_QUIET_SECONDS`. It lists the directory again after reading and discards the capture if anything differs. So a database and its write-ahead log always fit together. Only chunks that no named packlet has are uploaded, in the order packlets, listing parts, record. A capture has less priority than flushes and reads of the Space: it waits while either is under way.
>
> A directory that is larger than its limit, or has more than `BUILD_CACHE_FILES_MAX` files, is not stored, and `status` says so. The last stored state stays. The tool's own command, such as `pnpm store prune` or `uv cache prune`, makes it smaller. A host that could not restore an existing state because the bucket did not answer stores nothing for that cache, so that a nearly empty state does not become the newest.
>
> | Cache | Variables | Remarks |
> |---|---|---|
> | `cargo` | `CARGO_HOME={dir}` | `bin` and `credentials.toml` in it are links to those in the user's own `~/.cargo`, and `config.toml` too unless Cargo finds it from the mountpoint upwards. Links are not captured |
> | `npm` | `NPM_CONFIG_CACHE={dir}` | |
> | `pnpm` | `PNPM_CONFIG_STORE_DIR={dir}` | Needs pnpm 11, the first that reads variables of this form only. pnpm copies into `node_modules/`, because the mount is another file system. In a project with `virtualStoreType: global` it puts the files beside the store with hard links, and only links into `node_modules/` |
> | `uv` | `UV_CACHE_DIR={dir}` | uv copies into `.venv/`, because the mount is another file system |
> | `pip` | `PIP_CACHE_DIR={dir}` | |
>
> ---
>
> ## Endpoint
>
> While the Space is attached, `kleya-spaced` listens on `127.0.0.1` at a port that the system chooses. It serves `GET`, `HEAD` and `PUT` for `/v1/<cache>/<key>` to requests with the bearer token of this attachment, 32 random bytes that only `exec-env` hands out. A request without it gets `401`. The token replaces the owner check of the mount, which macOS does not offer for TCP.
>
> | Request | Answer |
> |---|---|
> | `GET`, `HEAD` for a known key | `200` once every chunk is verified |
> | A key that no accepted record has, or that does not arrive within `BUILD_CACHE_GET_TIMEOUT` | `404`, so the tool compiles |
> | `PUT` | `201` once the value is in the encrypted local store. The bucket is not waited for |
> | `PUT` of a reader | `403` |
> | `PUT` above `BUILD_CACHE_OBJECT_BYTES_MAX`, or without room on the disk | `413` or `507` |
> | Any request while the Space is suspended | `503` |
>
> The first hit in a packlet fetches the whole packlet into the chunk cache, because the results of one build were stored together. What a host reads there counts towards `cache_max_gib`. Values that are not uploaded yet stay until they are, but never hold up an unmount and are no unflushed edits.
>
> The state that a host stores for an `objects` cache names each key that the host has written or used, up to the size limit, the most recently used first. So keys that are in use stay in a recent record, and others end with the last record that names them. No time is kept for single keys.
>
> **`sccache`.** `compiled` needs `sccache` `0.20.0` or later and sets:
>
> | Variable | Value | Why |
> |---|---|---|
> | `RUSTC_WRAPPER` | `sccache` | Cargo compiles through it |
> | `SCCACHE_WEBDAV_ENDPOINT`, `_KEY_PREFIX`, `_TOKEN` | `{endpoint}`, `/v1/compiled`, `{token}` | The endpoint |
> | `SCCACHE_WEBDAV_DISABLE_CREATE_DIR`, `SCCACHE_SKIP_CACHE_CHECK` | `true` | Without them it sends `PROPFIND` and `MKCOL`, and writes a test object |
> | `SCCACHE_SERVER_UDS` | A socket in `{run}` named by a hash of the token and the workspace | Its server keeps the environment it was started with. A new token or workspace gets a new server |
> | `SCCACHE_BASEDIRS` | `{workspace}` and the directory of `cargo` | Workspaces and hosts with other paths share results |
> | `SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS` | `CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH` | A crate that embeds its own path is not shared between paths |
> | `SCCACHE_ALLOW_INCREMENTAL` | `cache` | The crates of the workspace, which Cargo compiles incrementally, are cached too. A new Node needs them most |
>
> Programs, dynamic libraries and procedural macros are linked on each host. `sccache` hashes `-C target-cpu=native` as text, so a build with that flag must not use `compiled` if the Nodes of the Space have different processors.
>
> ---
>
> ## Environment of programs
>
> `exec-env` returns, for each enabled cache, its state, the program it requires and its variables. `kleya space exec` adds the variables of a cache if it is `ready` and the program is on `PATH`. A variable that the caller has set is left alone, together with all others of that cache. While a cache is `restoring`, `exec` waits for it, for at most `BUILD_CACHE_EXEC_WAIT_SECONDS`, and shows the progress on stderr. After that the program starts without the variables of that cache, and the tool uses its own directory.
>
> A shell or harness that `kleya launch --space` or `kleya node harness --space` opens on a Node runs through `kleya space exec`, so it has the cache without a further step. `kleya node exec`, `kleya node apply` and `kleya connect` know nothing of Spaces: a command there has the cache if it is written as `kleya space exec --ws <ws> <name> -- <program>`.
>
> ---
>
> ## Limits and collection
>
> | Where | Limit | When it is reached |
> |---|---|---|
> | One cache of a host | `max_gib` of its definition, default `BUILD_CACHE_GIB_DEFAULT` | `directory`: not stored. `objects`: the least recently used keys are left out |
> | Chunk cache | `cache_max_gib`, as before | Eviction, as before |
> | Bucket | `build_cache.bucket_max_gib`, default `BUILD_CACHE_BUCKET_GIB_DEFAULT` | `kleya space gc` drops the oldest records |
> | Age | `BUILD_CACHE_RETENTION_SECONDS` | Readers ignore the record, and `kleya space gc` deletes it |
>
> `kleya space gc` treats the cache after it has finished with the data of the Space:
>
> 1. List `records/`. Drop each record that readers ignore because of its age or a clear, and each that cannot be verified and is older than `GC_RETENTION_SECONDS`.
> 2. Going from the newest record to the oldest, add up the sizes of the packlets that no newer one names. Drop the records from the first one on that exceeds the limit.
> 3. Delete the dropped records, then each listing part and packlet that no remaining record names and that is older than `GC_RETENTION_SECONDS`.
>
> The pass reads no listing. It may delete an entry that a host is about to name again: that host finds the packlet gone at its next capture and stores the chunks anew. An error ends only this pass. It is reported, the result for the Space's data stands, and the command exits `1`. An unreadable record in the cache never stops the collection of the Space's data.
>
> ### Clearing
>
> `kleya space cache clear` stores a root-signed [`BuildCacheClear`](canonical-types.schema.json) with the store's time, then deletes all records. A host reads this object when it attaches and before each capture. If it names a later time than the host has followed, the host deletes its directories and its index of keys and values before it stores or restores anything. Each record names the clear that its host has followed, and counts only if that is the current one. Until its next capture, a host goes on with what it has, and programs that use a directory while it is deleted can fail.
>
> ---
>
> ## Failures
>
> | Event | Result |
> |---|---|
> | Bucket not reachable | Directories and cached chunks go on working. Other keys are misses. Captures wait |
> | Cache deleted or damaged in the bucket | Misses. The next captures of attached hosts store what they have again |
> | Damaged chunk, listing part or packlet | The key is a miss, or the restore takes the next state |
> | `kleya-spaced` restarts or the grant ends | `sccache` cannot reach the endpoint and compiles locally. A program started after the next attach gets the new endpoint. Directories stay |
> | Two hosts capture at the same time | Each has its own record. The newer state of a directory is what later hosts restore, and what only the other one had is downloaded once more |
> | Disk below the reserve | Nothing is restored, and `PUT` answers `507` |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `sccache` treats an unreachable or failing cache as a miss. This was read in the source of `0.23.0`.
> - The key of `sccache` covers the compiler, its arguments, the sources and the variables that a crate reads. A build script or procedural macro that reads something else can get a stale result, as with a local `sccache`.
> - Files restored to another directory are valid for pnpm, npm, uv, pip and Cargo. Nobody promises this for uv, whose cache is versioned by directory names.
>
> **Decisions**
>
> - *Outside the slices.* **The cache is no fifth slice.** A slice is part of the tree and has a rule for whose edit wins. The cache has neither a path in the tree nor edits that must survive, and a separate prefix keeps its errors out of flushes, recovery and collection.
> - *Not through the mount.* **Stores are host directories and compiled results come over HTTP.** Reading 3,914 small files cold through the mount took 60 s at a round trip of 50 ms, about 15 ms each, so a store of 50,000 files would take some 13 minutes. The same content is a few hundred reads of 8 MiB packlets. Hard links also do not cross file systems.
> - *An existing protocol.* **WebDAV as `sccache` speaks it, without `PROPFIND` and `MKCOL`.** That leaves three methods of plain HTTP, which `ccache` and others use too. Giving `sccache` the bucket directly would bypass encryption, signatures and grants.
> - *Whole states for directories.* **The newest accepted state is restored whole, and states are not merged.** pnpm keeps an SQLite index and uv keeps pointers between files, so a union of two stores can be inconsistent. A host starts from the newest state and adds to it, so states converge.
> - *Trust by writer.* **Kleya does not check packages against lockfiles.** That needs a parser for each ecosystem and does not cover compiled results, which are the larger saving.
> - *`cache_write` is a right of its own and off by default.* **The owner names the Nodes whose builds everybody runs.** `--shared-write` would do, but also gives away branches.
> - *Retention by record.* **Records expire, not entries.** Hosts name again what they use. This needs no list of access times in the bucket and no further request.
>
> **Open questions**
>
> - (None at this stage.)

### `00-overview.md` → Goals (Add)

> 12. Give a new host the packages and compiled results that earlier hosts of the Space have stored, in a [build cache](07-build-cache.md) that can be lost without losing work.

### `00-overview.md` → Non-goals (Add)

> - Moving `target/`, `node_modules/` or `.venv/` between hosts. The [build cache](07-build-cache.md) stores what they are made from.
> - Acting as a package registry or proxy, or checking packages against lockfiles.

### `01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `BuildCacheName` | `^[a-z0-9][a-z0-9-]{0,31}$` | Name of a cache, and of its directory |
> | `BuildCacheKind` | `directory` \| `objects` | How tools use a cache |
> | `BuildCacheKey` | `^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$` (max 256 bytes, no `.` or `..` segment) | Key at the endpoint |
> | `PlatformName` | `^[a-z0-9][a-z0-9._-]{0,63}$` | Operating system, its version and architecture, or `any` |
> | `BUILD_CACHE_DEFINITIONS_MAX` | `16` | Caches of one Space, with the built-in ones |
> | `BUILD_CACHE_GIB_DEFAULT` / `MAX` | `10` / `256` | Size limit of one cache of a host, in GiB |
> | `BUILD_CACHE_BUCKET_GIB_DEFAULT` / `MAX` | `50` / `16_384` | Size limit of `build-cache/` that `gc` enforces, in GiB |
> | `BUILD_CACHE_RETENTION_SECONDS` | `2_592_000` | Age from which a record no longer counts (30 days) |
> | `BUILD_CACHE_RECORDS_MAX` | `256` | Newest records that a host reads |
> | `BUILD_CACHE_REFRESH_SECONDS` | `300` | Time between two looks for new records |
> | `BUILD_CACHE_FILES_MAX` | `262_144` | Files in the state of one cache |
> | `BUILD_CACHE_PARTS_MAX` / `BUILD_CACHE_PART_FILES` | `64` / `4_096` | Listing parts of one state, and files in each on average. The number of parts is the smallest power of two that is enough |
> | `BUILD_CACHE_PART_BYTES_MAX` | `16_777_216` | Decompressed size of one listing part (16 MiB) |
> | `BUILD_CACHE_PACKLETS_MAX` | `65_536` | Packlets that one record names |
> | `BUILD_CACHE_RECORD_BYTES_MAX` | `8_388_608` | Largest record that is read (8 MiB) |
> | `BUILD_CACHE_FETCHES_MAX` | `16` | Packlets that a restore reads at the same time |
> | `BUILD_CACHE_RESTORE_CANDIDATES` | `3` | States that a restore tries |
> | `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` | `300` | Shortest time between two captures of a cache. The first one does not wait |
> | `BUILD_CACHE_QUIET_SECONDS` | `30` | Time without a change before a cache is captured |
> | `BUILD_CACHE_EXEC_WAIT_SECONDS` | `60` | Longest wait of `kleya space exec` for a restore |
> | `BUILD_CACHE_GET_TIMEOUT` | `5 s` | Limit on one `GET` at the endpoint (`space-daemon`) |
> | `BUILD_CACHE_OBJECT_BYTES_MAX` | `268_435_456` | Largest value at the endpoint (256 MiB) |
> | `BUILD_CACHE_CONNECTIONS_MAX` | `256` | Connections to the endpoint (`space-daemon`) |
>
> Compile-time assertions also verify `BUILD_CACHE_PARTS_MAX * BUILD_CACHE_PART_FILES == BUILD_CACHE_FILES_MAX`, `BUILD_CACHE_QUIET_SECONDS < BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` and `GC_RETENTION_SECONDS < BUILD_CACHE_RETENTION_SECONDS`.

### `01-domain-model.md` → Entities (Modify)

In the entry **`SpaceConfig`**, current text:

> and optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks.

Becomes:

> optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `build_cache` (`BuildCacheConfig`) with the caches that are disabled or added and the limit in the bucket. `AttachGrant` carries it, so a Node has the settings of the owner.

In the entry **`SpaceGrant`**, current text:

> It is covered by the root signature and never affects authorization.

Becomes:

> It is covered by the root signature and never affects authorization. An optional `cache_write` makes a writer that is limited to workspaces a [cache writer](07-build-cache.md#trust). It is part of the signed body only when it is true, and a grant for a reader never has it.

### `01-domain-model.md` → Entities (Add)

> - **`BuildCacheDefinition`** — how one cache is reached and what is kept of it: `name`, `kind`, `platform` (`host` or `any`), `requires`, `env`, `include`, `exclude`, `home_links` and `max_gib`.
> - **`BuildCacheRecord`** — signed state of the caches of one host at `build-cache/records/<endpoint_mac>.sealed`: `author_endpoint`, `updated_at`, `cleared_at`, one `BuildCacheState` (name, platform, files, bytes, listing parts) for each cache, and the packlets that they need with their sizes.
> - **`BuildCacheListing`** — one part of the files of a state.
> - **`BuildCacheClear`** — root-signed time before which nothing in the cache counts.
> - **`BuildCacheStatus`** — what a host has of one cache: state (`ready`, `restoring`, `off`, `failing`), sizes, hits, misses, its last capture and its last error.

### `01-domain-model.md` → Required query patterns (Add)

> | Query | Access path | Where used |
> |---|---|---|
> | Find the states of the build cache | S3 `LIST build-cache/records/` + `GET` of changed records | Attach, and every `BUILD_CACHE_REFRESH_SECONDS` |
> | Look up a compiled result | In-memory map from key to chunks, from the listings of accepted records -> chunk cache -> S3 `GET` of the packlet | `GET` at the [endpoint](07-build-cache.md#endpoint) |

### `02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> - The [build cache](07-build-cache.md) does not change what Slice 4 is. `target/`, `node_modules/` and `.venv/` are still made on each host and never uploaded. The cache lies outside the mount and gives the tools what they make these directories from.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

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
>     ├── cleared.sealed                        # SealedEnvelope<BuildCacheClear>
>     ├── records/<endpoint_mac>.sealed         # SealedEnvelope<BuildCacheRecord>
>     ├── listings/<blake3>.list                # Immutable encrypted lists of cached files
>     └── packlets/<blake3>.spack               # Immutable encrypted chunk bundles of the cache
> ```

### `03-sparse-storage-and-s3.md` → Authority of stored records (Add)

A row for the table of records:

> | Record | `record_time` | Grant required, and further rules |
> |---|---|---|
> | `BuildCacheRecord` | `updated_at` | Any writer. [Trust](07-build-cache.md#trust) decides which hosts use it. One that fails is ignored and never stops anything |

### `03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

Current text:

> Four objects are not judged by storage time.

Becomes:

> Five objects are not judged by storage time. `BuildCacheClear` is signed by the root key, and the one with the latest `cleared_at` that a host has seen counts.

Current text:

> A `ClaimRecord` is the exception: one that fails does not count as a claim and stops nothing.

Becomes:

> Two kinds of records are exceptions, because nothing depends on them: a `ClaimRecord` that fails does not count as a claim, and a `BuildCacheRecord` that fails gives no entries. Neither stops anything.

### `03-sparse-storage-and-s3.md` → Garbage collection (Add)

> 8. Collect the [build cache](07-build-cache.md#limits-and-collection). This happens only after steps 1 to 7 have succeeded, and its errors do not change their result.

### `04-mesh-and-credentials.md` → What a grant for a Node allows (Add)

> **`--cache-write`** signs `cache_write` into a limited grant. The entries that the Node stores in the [build cache](07-build-cache.md#trust) are then used by every host of the Space. Without it, only hosts that have one of its workspaces use them. An unlimited writer grant includes the right. A live grant covers a request with `--cache-write` only if it has the right, and a new grant without it is named on stderr like any other loss.

### `05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Add)

> The [build cache](07-build-cache.md) takes no part in the steps. The endpoint closes with step 2. A capture that is under way goes on during steps 3 and 4 and is abandoned when they end, so it adds no time. What is not captured is no reason to retain the local store and is not reported as unflushed. The directories of the cache stay on the host for the next mount. `--discard` deletes them, and so does a host whose grant was revoked.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Add)

> | Operation during outage | Behavior while cut off from S3 and peers | Behavior on recovery |
> |---|---|---|
> | Builds with the [build cache](07-build-cache.md) | Restored directories and cached chunks are used. Any other key is a miss after at most `BUILD_CACHE_GET_TIMEOUT` | Captures go on |

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space exec --ws <ws> <name> -- <program> [arg...]
> ```

Becomes:

> ```text
> kleya space exec --ws <ws> [--chdir] <name> [-- <program> [arg...]]
> kleya space cache status <name> [--json]
> kleya space cache save <name>
> kleya space cache clear <name> [--local] [--yes]
> ```

The options of `kleya space attach` there gain `[--cache-write]`.

In the paragraph **`exec`**, current text:

> A program started by `kleya node harness` is not watched in this way. It gets read-only errors from the mount.

Becomes:

> Without a program, `exec` starts the login shell of the user. `--chdir` starts the program in `ws/<ws>`. The program also gets the variables of the [build cache](07-build-cache.md#environment-of-programs). A program that `kleya node harness --space` or `kleya launch --space --connect` starts runs through `kleya space exec --chdir` on the Node, so all of this holds for it too. One started without `--space` is not watched, and gets read-only errors from the mount.

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **`cache status`** prints one line for each cache of this host, and what the bucket holds as far as the host has read it:
>
> ```text
> cache <name> state=<state> platform=<platform> files=<n> size=<bytes> hits=<n> misses=<n> last_saved=<time> last_error=<error>
> bucket size=<bytes> limit=<bytes>
> ```
>
> `--json` has the same as a list of [`BuildCacheStatus`](canonical-types.schema.json). `kleya space status` shows one line, `cache ready=<n> restoring=<n> failing=<n>`, and its `--json` has the list as `build_cache`. A failing cache does not change the exit code of either.
>
> **`cache save`** captures every cache now, also one that is not quiet, and returns when the record is stored. It exits `74` if that fails or a directory goes on changing. It is for a Node that ends right after a build.
>
> **`cache clear`** [empties the cache for all hosts](07-build-cache.md#clearing). It uses the root key and the worker, asks first, and exits `10` without a yes. It works also if the Space is not mounted. With `--local` it deletes only what this host has, needs no key and asks nothing.
>
> **`gc`** also collects the [build cache](07-build-cache.md#limits-and-collection), and `gc-report` has the result as `build_cache`. If only that part fails, the command says so on stderr and exits `1`.

### `02-cli-surface.md` → Subcommands (Modify)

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

### `02-cli-surface.md` → Output conventions (Add)

> - `kleya space cache status --json` emits `BuildCacheStatus` items in a `JsonList`. `kleya space cache clear` asks on **stderr** before it empties the cache for all hosts, and `--yes` answers in advance.

### `cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

In the row **Spaces (local)**, `exec\|gc` becomes `exec\|cache\|gc`. In the row **Spaces (remote attach)**, current text:

> `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS])`

Becomes:

> `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--cache-write]`

### `cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> 5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Becomes:

> 5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly. The shell or harness is an ordinary `kleya/node/1` run of `kleya space exec --ws <ws> --chdir <space>` on the Node, which gives it the credentials, VCS identity and [build cache](../../spaces/specs/07-build-cache.md) of the Space. Neither `kleya-noded` nor its protocol knows about Spaces.

### `05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, `sccache`, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`. `sccache` has a pinned version, because the [build cache of Spaces](spaces/specs/07-build-cache.md#endpoint) depends on its options.

### `07-error-model.md` → Exit-code mapping (Add)

> `kleya space gc` exits `1` when it has finished with the data of the Space and only the collection of the [build cache](spaces/specs/07-build-cache.md#limits-and-collection) failed. `kleya space cache save` and `cache clear` return `Io` (74) when the bucket cannot be reached or a directory does not come to rest. A cache that fails in the background changes no exit code.

### `08-testing.md` → Regression coverage (Add)

> - Verify the build cache of Spaces with explicit grants: every combination of cache writer, limited writer of the same and of another workspace, and reader, for both kinds; that a change of the grant deletes what it would no longer accept; that a record of a revoked, expired or foreign member, or from before a clear, gives nothing; and that a tampered record, listing part or chunk never reaches a tool.
> - Verify restores and captures: a tool sees a complete directory or none; paths with `..`, absolute paths and links out of the directory are refused in stored lists; a directory that changes while it is read is not stored; a failed read of the bucket never leads to a newer, emptier state; credentials are not stored whatever a definition says.
> - Verify the endpoint with a real `sccache` and a small crate: a second host with an empty `target/` and another mountpoint gets hits, and a build succeeds with the endpoint gone, slow, full and without its token. Real pnpm, npm, uv, pip and Cargo install offline from a directory restored under another path.
> - Verify that the cache takes nothing from the Space: a flush, unmount and collection have the same result with `build-cache/` missing, damaged or unreachable.

### `spaces/README.md` → page index (Add)

> | [`specs/07-build-cache.md`](specs/07-build-cache.md) | Shared package stores and compiled results: trust, storage, loopback endpoint, capture, and collection |

---

## Type changes

Fragment for [`.specs/spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json). `SpaceConfig` and `SpaceGrant` gain one optional property each, and the messages below replace or join the variants of the same `kind`; everything else in them stays.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "BuildCacheName": { "$comment": "New.", "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,31}$" },
    "BuildCacheKind": { "$comment": "New.", "type": "string", "enum": ["directory", "objects"] },
    "PlatformName": { "$comment": "New.", "type": "string", "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$" },
    "BuildCacheDefinition": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "kind", "platform", "requires", "env"],
      "properties": {
        "name": { "$ref": "#/$defs/BuildCacheName" },
        "kind": { "$ref": "#/$defs/BuildCacheKind" },
        "platform": { "enum": ["host", "any"] },
        "requires": { "type": "string", "pattern": "^[A-Za-z0-9._+-]{1,64}$", "description": "Program that must be on PATH." },
        "env": {
          "type": "object",
          "minProperties": 1,
          "maxProperties": 32,
          "propertyNames": { "pattern": "^[A-Z][A-Z0-9_]{0,127}$" },
          "additionalProperties": { "type": "string", "maxLength": 1024 }
        },
        "include": { "type": "array", "maxItems": 32, "items": { "type": "string", "minLength": 1, "maxLength": 256 }, "description": "Paths below the directory that are kept. Everything if empty." },
        "exclude": { "type": "array", "maxItems": 32, "items": { "type": "string", "minLength": 1, "maxLength": 256 } },
        "home_links": {
          "type": "object",
          "maxProperties": 16,
          "additionalProperties": { "type": "string", "pattern": "^~/.+" },
          "description": "Names in the directory that link to files of the user. Never captured."
        },
        "max_gib": { "type": "integer", "minimum": 1, "maximum": 256, "default": 10 }
      }
    },
    "BuildCacheConfig": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean", "default": true },
        "disable": { "type": "array", "maxItems": 16, "uniqueItems": true, "items": { "$ref": "#/$defs/BuildCacheName" } },
        "definitions": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/BuildCacheDefinition" } },
        "bucket_max_gib": { "type": "integer", "minimum": 1, "maximum": 16384, "default": 50 }
      }
    },
    "SpaceConfig": {
      "$comment": "Changed: build_cache is new. All other properties, required and the condition on key_store stay as they are.",
      "properties": { "build_cache": { "$ref": "#/$defs/BuildCacheConfig" } }
    },
    "SpaceGrant": {
      "$comment": "Changed: cache_write is new. All other properties and required stay as they are.",
      "properties": {
        "cache_write": { "const": true, "description": "Makes a limited writer a cache writer. Left out of the signed CBOR body when unset, and never set for a reader." }
      }
    },
    "BuildCacheState": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "platform", "captured_at", "files", "bytes", "parts"],
      "properties": {
        "name": { "$ref": "#/$defs/BuildCacheName" },
        "platform": { "$ref": "#/$defs/PlatformName" },
        "captured_at": { "type": "integer", "minimum": 0 },
        "files": { "type": "integer", "minimum": 0, "maximum": 262144 },
        "bytes": { "type": "integer", "minimum": 0 },
        "parts": {
          "type": "array",
          "minItems": 1,
          "maxItems": 64,
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
          "description": "Listing parts in the order of their hash prefix. The count is a power of two."
        }
      }
    },
    "BuildCacheRecord": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "author_endpoint", "updated_at", "cleared_at", "states", "packlets", "signer_public_key", "grant", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "author_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "updated_at": { "type": "integer", "minimum": 0 },
        "cleared_at": { "type": "integer", "minimum": 0, "description": "The BuildCacheClear that the host has followed, or 0." },
        "states": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/BuildCacheState" } },
        "packlets": {
          "type": "array",
          "maxItems": 65536,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["digest", "bytes"],
            "properties": {
              "digest": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
              "bytes": { "type": "integer", "minimum": 1, "maximum": 16777216 }
            }
          }
        },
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
            "required": ["path"],
            "properties": {
              "path": { "type": "string", "minLength": 1, "maxLength": 1024 },
              "executable": { "type": "boolean", "default": false },
              "size": { "type": "integer", "minimum": 0 },
              "inline_b64": { "type": "string", "maxLength": 1368 },
              "chunks": { "type": "array", "minItems": 1, "items": { "$ref": "#/$defs/ChunkRef" } },
              "link": { "type": "string", "minLength": 1, "maxLength": 1024, "description": "Relative target of a symbolic link that stays inside the directory." }
            },
            "oneOf": [
              { "required": ["size", "inline_b64"] },
              { "required": ["size", "chunks"] },
              { "required": ["link"] }
            ]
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
    "BuildCacheStatus": {
      "$comment": "New. Items of the cache-status response and of build_cache in the status response.",
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "kind", "platform", "state", "files", "bytes", "limit_bytes", "hits", "misses"],
      "properties": {
        "name": { "$ref": "#/$defs/BuildCacheName" },
        "kind": { "$ref": "#/$defs/BuildCacheKind" },
        "platform": { "$ref": "#/$defs/PlatformName" },
        "state": { "enum": ["ready", "restoring", "off", "failing"] },
        "files": { "type": "integer", "minimum": 0 },
        "bytes": { "type": "integer", "minimum": 0 },
        "limit_bytes": { "type": "integer", "minimum": 1 },
        "restored_bytes": { "type": "integer", "minimum": 0 },
        "restore_bytes": { "type": "integer", "minimum": 0 },
        "hits": { "type": "integer", "minimum": 0 },
        "misses": { "type": "integer", "minimum": 0 },
        "saved_at": { "type": "integer", "minimum": 0 },
        "error": { "type": "string", "minLength": 1 }
      }
    },
    "ExecEnvCache": {
      "$comment": "New.",
      "type": "object",
      "additionalProperties": false,
      "required": ["status", "requires", "env"],
      "properties": {
        "status": { "$ref": "#/$defs/BuildCacheStatus" },
        "requires": { "type": "string", "minLength": 1 },
        "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Empty unless the cache is ready. Holds the token of the endpoint, so it is never logged." }
      }
    },
    "SpaceIpcRequest": {
      "$comment": "Changed: two new variants.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "enum": ["cache-status", "cache-save"] }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "cache-clear-local" }
          }
        }
      ]
    },
    "SpaceIpcResponse": {
      "$comment": "Changed: exec-env gains caches; cache-status is new and answers all three requests. The status response gains the optional build_cache, an array of BuildCacheStatus.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "env", "caches"],
          "properties": {
            "kind": { "const": "exec-env" },
            "env": { "type": "object", "additionalProperties": { "type": "string" } },
            "caches": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/ExecEnvCache" } }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "caches", "bucket_limit_bytes"],
          "properties": {
            "kind": { "const": "cache-status" },
            "bucket_bytes": { "type": "integer", "minimum": 0, "description": "Size of the packlets that the records read so far name. Absent before the first look." },
            "bucket_limit_bytes": { "type": "integer", "minimum": 1 },
            "caches": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/BuildCacheStatus" } }
          }
        }
      ]
    },
    "WorkerRequest": {
      "$comment": "Changed: cache-clear is new. The root key signs the clear in kleya; the worker only stores it and deletes the records.",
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
        "bytes": { "type": "integer", "minimum": 0, "description": "Size of the packlets that are, or with dry_run would be, deleted." },
        "error": { "type": "string", "minLength": 1 }
      }
    }
  }
}
```

---

## Implementation notes

### Measure first

The design rests on reasoning from measured limits of the mount, not on measurements of the cache. PR 1 delivers a script and its numbers for one Linux Node in the region of the bucket, before anything that is hard to change is built:

| Question | Compare | What the answer decides |
|---|---|---|
| Is a restored store faster than the registry? | `pnpm install --frozen-lockfile`, `npm ci`, `uv sync` and `cargo fetch` with an empty store, and with one unpacked from 8 MiB objects of the same bucket, download included | A `directory` cache that does not at least halve the time is off by default. uv itself advises CI jobs to keep only the wheels they built and to download the others |
| What do small files in the mount cost? | `pnpm install` with a warm store and `virtualStoreType` `project` and `global`; `uv sync` with a warm cache and `.venv` in the mount and beside the cache | The first open question |
| What does `sccache` save? | A clean build of this workspace with no cache, a local `sccache`, and `sccache` against an HTTP server that adds 30 ms to each first read of a packlet, all with `target/` in the mount | The target is a third of the time of the build without a cache. If writing `target/` dominates, that has to be solved first |
| What does a capture cost? | Listing and hashing a store of 100,000 files twice, during a build | `BUILD_CACHE_CAPTURE_INTERVAL_SECONDS` |
| How large is it? | Bytes of each cache for this repository, and of `compiled` after a day of edits | The default limits |

### Order of the work

Each PR passes the full test suite and is useful or invisible by itself.

1. **Measurements.** Script under `scripts/`, numbers in the PR. Adjust the limits and defaults here.
2. **`exec` on Nodes.** `--chdir`, the login shell, and `kleya launch --space --connect` and `kleya node harness --space` through `kleya space exec`. It is independent of the cache and closes a gap: the canonical page says that a harness opens in the workspace, but [`node.rs:621`](../../crates/kleya-cli/src/node.rs) only attaches the Space and runs the program with the plain environment of `kleya-noded`.
3. **Types and trust in `space-core`.** Names, limits, definitions, records, listing codec, division into parts, `cache_write`, and one pure function that decides from two grants whether an entry may be used. Schema and unit tests.
4. **Storage in `space-daemon`.** Reading and writing records, listings and packlets under `build-cache/`, with the object-store fake; the collection pass; `cache clear`.
5. **`compiled`.** Endpoint, `exec-env`, `cache status`, `cache save`, and `sccache` in the bootstrap template with its snapshots. This is the largest saving and needs no directory.
6. **Directories.** Restore, capture and the `cargo` definition, then `npm`, `pnpm`, `uv` and `pip` as data.
7. **Owner's controls and documentation.** `--cache-write` on the three commands, custom definitions, user documentation and the skill.

`cache_write` exists in the types from PR 3 on, so that no signed format changes later.

### Entry points

| Code | Change |
|---|---|
| [`crates/space-core/src/model/records.rs`](../../crates/space-core/src/model/records.rs) (`SpaceConfig` at 202, `SpaceGrant` at 459) | New fields; `allows_cache_write` beside `allows_shared_write` |
| [`crates/space-core/src/model/ipc.rs`](../../crates/space-core/src/model/ipc.rs) | New requests, `caches` in `ExecEnv` |
| [`crates/space-core/src/packlet.rs`](../../crates/space-core/src/packlet.rs), [`crypto/kdf.rs:371`](../../crates/space-core/src/crypto/kdf.rs) | Packlets are reused as they are; new object keys |
| [`crates/space-daemon/src/service.rs`](../../crates/space-daemon/src/service.rs) (`handle_exec_env` at 1144) | Variables of the caches. The name check is `is_allowed_exec_env_key` |
| `crates/space-daemon/src/build_cache/` (new) | `records`, `restore`, `capture`, `endpoint` |
| [`crates/space-daemon/src/gc.rs`](../../crates/space-daemon/src/gc.rs) (`run_gc` at 96) | The pass after `sweep` |
| [`crates/kleya-cli/src/space/exec.rs`](../../crates/kleya-cli/src/space/exec.rs) | Waiting, `PATH` lookup, `--chdir`, login shell |
| [`crates/kleya-cli/src/space/grants.rs`](../../crates/kleya-cli/src/space/grants.rs) (`keep_grant` at 341) | `--cache-write` when a live grant is compared |
| [`crates/kleya-cli/src/node.rs`](../../crates/kleya-cli/src/node.rs) (471, 621) | The two callers that open a shell or harness |
| [`setup_devbox.sh.j2`](../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) (40) | Pinned `sccache` with the `cargo binstall` call that installs `jj` |

`space-daemon` gets `hyper` and `hyper-util` as direct dependencies. Both are in `Cargo.lock` already. No other crate changes its dependencies, and none of the boundaries in `AGENTS.md` moves: `kleya-cli` sees the cache only through IPC types, and the worker does everything that needs the bucket.

### User documentation

- `docs/spaces.md`: a section "Build cache" after "Attaching Spaces to remote Nodes", with a first example of two Nodes, who may write, secrets, `target-cpu=native`, clearing after an incident, and a custom definition for `ccache`. "What a Node may change", "Garbage collection" and "What stays on a host" each get a paragraph.
- `docs/configuration.md`: `build_cache` in the file of a Space, the directory in "Local files and directories". `docs/cli-reference.md`: `kleya space cache`, `--cache-write`, `exec --chdir`, exit `1` of `gc`. `docs/troubleshooting.md`: no hits, a cache above its limit, and `sccache --show-stats`.
- `skills/using-kleya/SKILL.md`: builds in a Space run through a harness or `kleya space exec`; when to give `--cache-write`, and that an agent does not decide that alone.

### References

- `sccache` `0.23.0`: [Rust](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Rust.md), [WebDAV](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Webdav.md), [configuration](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Configuration.md). The options used here are first documented in the tag `v0.20.0`.
- Cargo: [Cargo home](https://doc.rust-lang.org/cargo/guide/cargo-home.html). `src/sources/registry/download.rs` returns a cached `.crate` that is not empty without checking it.
- pnpm: [store settings](https://pnpm.io/settings/store), [global virtual store](https://pnpm.io/global-virtual-store).
- uv: [cache](https://docs.astral.sh/uv/concepts/cache/), [project environments](https://docs.astral.sh/uv/concepts/projects/layout/).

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

- Nodes of one Space mostly run the same image, so they share a platform name.
- The bucket is in or near the region of the Nodes that build. A distant laptop gains less, and can disable the cache for itself in its own `SpaceConfig`, after which its grants give Nodes the same setting.
- Nobody uses Spaces in production yet, so formats change without a migration.

**Decisions**

- *One page for the mechanism.* **`07-build-cache.md` holds it, and the other pages only point there.** The cache shares formats with the Space but none of its guarantees, and a reader of the storage page should not have to separate the two.
- *`sccache` is installed on every Node.* **The bootstrap script installs it, also without Spaces.** The script does not know whether a Space will be attached later, and an unused program changes nothing: only `kleya space exec` sets `RUSTC_WRAPPER`.
- *pnpm is not installed.* **The cache is used once pnpm is there.** A project chooses its package manager and version, and the bootstrap script installs none beyond npm today.
- *The environment travels through `kleya space exec`.* **Programs of a Space on a Node are started by the `kleya` that every Node already has.** The alternatives were variables in `NodeRequest::Run`, which would carry the endpoint's token through two more daemons, and a file that `kleya-noded` reads, which would tie Nodes to Spaces.
- *Not a pull-through registry proxy.* **Stores are kept as the tools write them.** A proxy would let lockfiles protect against a hostile writer, but needs the protocol, the URLs and the logins of each registry, and gives nothing for compiled results.
- *Limited Nodes do not feed all others by default.* **A second Node with another `--ws` starts with what cache writers have stored, and with nothing if there is none.** This gives up part of the benefit. Any other default would let each agent Node run code on every other one.

**Open questions**

- *Where should installed packages be?* With a warm store, `node_modules/` and `.venv/` are still copied file by file into the mount. pnpm and uv can both keep the files beside the store and only link to them: pnpm with `virtualStoreType: global`, which it calls experimental for projects, and uv with the preview feature `centralized-project-envs`. A variable would impose either on every project. **Recommended:** set neither by default, and describe both in `docs/spaces.md`. If PR 1 shows that a warm install into the mount takes more than half as long as a cold one, set the variable for that tool in its built-in definition, because the cache then has no other way to keep its promise.
- *Should the build of incremental crates be shared?* `SCCACHE_ALLOW_INCREMENTAL=cache` stores a result after every edit, and a hit can make the next rebuild slower. **Recommended:** yes, because the workspace's own crates are most of a rebuild on a new Node; decide again with the sizes from PR 1.
- *Should the owner be able to make cache writing the default for a Space?* A field in `BuildCacheConfig` would save the flag for a team that trusts all its Nodes. **Recommended:** no. The flag is one word, and the consequence should be visible where a Node is launched.
- *Should `build-cache/` be collected without the owner?* Only `kleya space gc` deletes anything, so a Space whose owner never runs it grows without end. **Recommended:** keep it so for this change. `kleya space cache status` shows the size beside the limit.
- *Should a build with native CPU flags be detected?* Results for another processor fail with an illegal instruction. **Recommended:** document it, and do not add the processor to the platform name, which would split the cache of otherwise equal Nodes.

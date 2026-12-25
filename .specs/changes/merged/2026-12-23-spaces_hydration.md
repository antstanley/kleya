# Change: Parallel, adaptive and configurable Spaces hydration

**Status:** Merged · **Merged:** 2026-12-25 · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

`kleya-spaced` will connect to the other hosts of a Space by itself, hydrate chunks concurrently instead of one at a time, choose between peers and S3 from measured performance, start a second source when the first is slow, and read ahead on sequential access. The local chunk cache will evict in batches, protect free disk space and never fail a read because a chunk could not be stored. Operators will be able to override source selection with per-(reader, source) rules in `SpaceConfig`, matched on a root-signed `site` label carried by `SpaceGrant`.

---

## Motivation

Cold reads are serial at every level. `serve_connection` finishes one RPC before reading the next, `read_remote_payload` awaits one chunk at a time, directory prefetch fetches its batch in order, and `MeshHydrator::fetch_chunk` tries each peer in turn before S3. One slow chunk therefore stalls every process using the mount, and throughput is limited to one chunk per round trip whatever bandwidth is available.

Source order is also fixed. The best source depends on where the reader and the source are: an EC2 Node beside its bucket should read S3 before an operator laptop, while that laptop may prefer a LAN peer. [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md#hydration-and-locality-prefetch-flow) already specifies S3 over a throttled relay, but the code always tries peers first. Outside tests it has none to try: nothing calls `connect_peer`, although [`04-mesh-and-credentials.md`](../../spaces/specs/04-mesh-and-credentials.md#responsibilities) specifies peer discovery. Measurement can rank speed; only the operator knows cost and intent, so both are needed.

The local cache would limit any gain. Every hit commits a `redb` transaction, every insert scans the whole LRU table, and eviction stops exactly at the limit, so a full cache evicts on nearly every insert. A failed cache write also fails the read that fetched the chunk, and `FSSTAT3` always reports 1 TiB half free, so a full disk appears only as `NFS3ERR_IO`.

This change covers clean, re-fetchable chunks. Uploading, reclaiming and recovering local edits is [Durable Spaces edits](2026-12-23-spaces_durability.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`01-domain-model.md`](../../spaces/specs/01-domain-model.md) | Add `SiteLabel`, `HydrationStrategy`, hydration limits, `HydrationPolicy`, `HydrationStatus`; extend `SpaceConfig`, `SpaceGrant` and the byte-range query pattern |
| [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md) | Replace the hydration flow; add source selection, rules, packlet discovery, read-ahead and local cache reclamation sections |
| [`04-mesh-and-credentials.md`](../../spaces/specs/04-mesh-and-credentials.md) | Bind `site` into `SpaceGrant`; define when peers are dialed and cancellation-safe stream opening |
| [`05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | Add concurrent RPC dispatch, per-inode mutation ordering and disk-space reporting; clarify the cold-read row |
| [`06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | Add `--site`; add hydration and cache statistics to `Status` |
| [`02-cli-surface.md`](../../02-cli-surface.md) | Add `--site` to `kleya launch` and `kleya node harness` |
| [`08-testing.md`](../../08-testing.md) | Add hydration regression coverage |
| [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../../docs/spaces.md), [`docs/configuration.md`](../../../docs/configuration.md), [`docs/cli-reference.md`](../../../docs/cli-reference.md) and [`skills/using-kleya/`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `SiteLabel` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes, excludes `s3`) | Network location of a Space member, used only for hydration rules |
> | `HydrationStrategy` | `adaptive` \| `prefer` \| `fallback` \| `never` | How a reader uses a hydration source |
> | `HYDRATION_RULES_MAX` | `64` | Maximum rules in one `HydrationPolicy` |
> | `HYDRATION_INFLIGHT_CHUNKS_MAX` | `64` | Concurrent chunk flights per daemon |
> | `HYDRATION_PREFETCH_INFLIGHT_MAX` | `16` | Portion of those flights available to prefetch and read-ahead |
> | `HYDRATION_SOURCE_CONCURRENCY_DEFAULT` / `MAX` | `16` / `64` | Concurrent attempts per source |
> | `HYDRATION_ATTEMPT_TIMEOUT_MS` | `5_000` | Bound on one attempt against one source |
> | `HYDRATION_SAMPLES_MAX` / `MIN` | `64` / `8` | Outcomes retained per source / needed before they affect ranking |
> | `HYDRATION_SAMPLE_TTL_SECONDS` | `300` | Age at which an outcome is discarded |
> | `HEDGE_DELAY_MIN_MS` / `DEFAULT` / `MAX` | `10` / `100` / `1_000` | Bounds and unsampled default for the hedge delay |
> | `HEDGE_BUDGET_PERCENT` | `10` | Maximum hedged share of recent foreground flights |
> | `READAHEAD_CHUNKS_MIN` / `MAX` | `4` / `32` | Sequential read-ahead window |
> | `READAHEAD_FILES_MAX` | `1_024` | Inodes with tracked sequential state |
> | `PREFETCH_MAX_FILES` / `PREFETCH_MAX_BYTES` | `32` / `1_048_576` | Files and bytes queued by one directory prefetch |
> | `PEER_REFRESH_SECONDS` | `60` | Interval for reading `peers/` and dialing peers without a session |
> | `PACKLET_DISCOVERY_CONCURRENCY` | `16` | Concurrent packlet header reads |
> | `PACKLET_DISCOVERY_INTERVAL_MS` | `1_000` | Minimum gap between S3 packlet listings |
> | `NFS_INFLIGHT_RPCS_MAX` | `128` | Concurrent RPCs per NFS connection |
> | `NFS_COLD_RPCS_MAX` | `96` | Portion of those RPCs that may wait for the store, a peer or an inode lock |
> | `CACHE_LOW_WATER_PERCENT` | `90` | Share of `cache_max_gib` that eviction reduces the cache to |
> | `CACHE_RECENCY_PERSIST_SECONDS` | `10` | Maximum age of unpersisted access order |
> | `PREFETCH_PROTECT_SECONDS` | `60` | Time an unread prefetched chunk is protected from early eviction |
> | `DISK_RESERVE_PERCENT` / `DISK_RESERVE_BYTES_MAX` | `5` / `10_737_418_240` | Free space the cache leaves on its volume: the smaller of the two |

Append to the compile-time assertion list:

> `HYDRATION_PREFETCH_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX`, `HYDRATION_SOURCE_CONCURRENCY_DEFAULT <= HYDRATION_SOURCE_CONCURRENCY_MAX`, `HYDRATION_SAMPLES_MIN < HYDRATION_SAMPLES_MAX`, `HEDGE_DELAY_MIN_MS < HEDGE_DELAY_DEFAULT_MS`, `HEDGE_DELAY_DEFAULT_MS < HEDGE_DELAY_MAX_MS`, `HEDGE_DELAY_MAX_MS < HYDRATION_ATTEMPT_TIMEOUT_MS`, `HYDRATION_ATTEMPT_TIMEOUT_MS < COLD_READ_TIMEOUT_SECONDS * 1_000`, `READAHEAD_CHUNKS_MIN < READAHEAD_CHUNKS_MAX`, `NFS_COLD_RPCS_MAX < NFS_INFLIGHT_RPCS_MAX` and `CACHE_LOW_WATER_PERCENT < 100`.

### `01-domain-model.md` → Entities (Modify)

Append to `SpaceConfig`:

> An optional `hydration` (`HydrationPolicy`) holds source rules.

Append to `SpaceGrant`:

> An optional `site` (`SiteLabel`) names the member's network location. It is covered by the root signature and never affects authorization.

Add:

> - **`HydrationPolicy` & `HydrationRule`** — operator overrides for chunk source selection. The policy holds an optional `local_site` (`SiteLabel` signed into the grant by a local `kleya space mount`) and an ordered `rules` list. Each rule holds a `reader` selector, a `source` selector, a `strategy` and an optional `max_concurrency`. A selector is `*`, a `SiteLabel` or an `IrohEndpointId`; a source selector may also be `s3`. `*` matches every member, and as a source also `s3`.
> - **`HydrationStatus`** — part of the `status` response: this host's `site`, counters and latency for each source, `policy_blocked_reads`, and a `CacheStatus` with the size, limit and evictions of the chunk cache. It is absent only if the daemon has had no grant since it started.

### `01-domain-model.md` → Required query patterns (Modify)

> | Hydrate file byte range | Local upper extent -> local NVMe chunk LRU -> shared chunk flight over ranked peers (`FETCH_CHUNKS`) and S3 (`PackletHeader` offset + `Range GET`) | `NFSPROC3_READ` |

### `03-sparse-storage-and-s3.md` → Hydration and locality prefetch flow (Modify)

Replace the section body, which is the diagram and the paragraph after it:

> ```text
> NFSPROC3_READ(inode, offset, count)
>   ├─▶ Local upper extents exist? ──yes──▶ AEAD-open local 64 KiB extents (0 ms WAN)
>   └─▶ Map [offset, offset+count) to ChunkRef slice; for every chunk concurrently:
>         ├─▶ Hit in local encrypted NVMe LRU cache? ──yes──▶ AEAD-open + return
>         └─▶ Miss: join the chunk's flight, or start one
>               1. Rank eligible sources (rules, then measured cost)
>               2. Attempt the first source
>               3. Miss or error ──▶ attempt the next source immediately
>                  No answer within the hedge delay ──▶ also attempt the next source
>               4. First verified chunk wins; seal into local LRU; wake every waiter
>         Assemble chunks in file order, then reply
> ```
>
> **Flights.** At most one flight exists per `Blake3Digest`; reads, prefetch and read-ahead for the same chunk share it. A flight is owned by the daemon rather than the RPC that started it, so it survives a client retry. It ends at the first verified chunk, when every eligible source has missed or failed, or at `COLD_READ_TIMEOUT_SECONDS`. Requests still waiting then start another flight, with the backoff and limits in [`05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix). The time limit of a chunk runs from the start of its first flight, so the chunks of a large file that still wait for a free flight do not time out. A flush that has to read a chunk outside its carry set uses the same flights.
>
> When the server stops, it aborts every flight that no flush waits for; the flush that follows can start its own. Grant expiry and revocation abort all flights. No flight outlasts the keys, and an aborted flight never writes to the cache.
>
> **Verification.** Both sources verify `blake3(plaintext) == digest` before a chunk can win. "Not found", an error or a failed verification never completes a flight while another eligible source remains.
>
> **Concurrency.** A daemon runs at most `HYDRATION_INFLIGHT_CHUNKS_MAX` flights. Prefetch and read-ahead hold at most `HYDRATION_PREFETCH_INFLIGHT_MAX`, so they cannot starve foreground reads. A foreground read that joins a prefetch flight promotes it to foreground, also while it is running.
>
> **Directory prefetch.** The first successful cold read in a directory queues sibling `SingleChunk` files, bounded by `PREFETCH_MAX_FILES` and `PREFETCH_MAX_BYTES`, once per directory per mount.
>
> **Sequential read-ahead.** When two reads of a `Chunked` file cover the same or adjacent chunks and advance through the file, `kleya-spaced` queues the next `READAHEAD_CHUNKS_MIN` chunks. The window doubles on each further advance up to `READAHEAD_CHUNKS_MAX` and resets when a read lands outside it. Reads arriving out of order inside the window do not reset it.

### `03-sparse-storage-and-s3.md` → Hydration source selection (Add)

Insert after the hydration flow section:

> Every connected peer and S3 is a **source**. A peer counts only while both hosts hold the same key generation and neither access record ends the other's grant, because no session exists otherwise. The first matching rule gives each source a strategy; an unmatched source is `adaptive`.
>
> | Strategy | Behavior |
> |---|---|
> | `prefer` | Ranked ahead of `adaptive` sources |
> | `adaptive` | Ranked by measured cost |
> | `fallback` | Attempted only after every `prefer` and `adaptive` source has missed or failed; never the target of a hedge |
> | `never` | Not used for chunk hydration |
>
> **Ranking.** Sources are ordered by strategy class, then by cost: median latency divided by hit rate over the retained outcomes, with hit rate floored at `1/64`. A source with fewer than `HYDRATION_SAMPLES_MIN` outcomes has no cost and ranks after measured sources in its class. Ties, including a cold start, resolve to peers in endpoint order and then S3. After three consecutive failures a source ranks last in its class for 5 seconds.
>
> **Samples.** Each source retains up to `HYDRATION_SAMPLES_MAX` outcomes younger than `HYDRATION_SAMPLE_TTL_SECONDS`. Hits record latency. Misses and failures count against the hit rate only. When an attempt is cancelled because one that started later has won, it records its elapsed time as latency and does not affect the hit rate, so a source that keeps losing still accumulates evidence of being slow. Any other cancelled attempt records nothing: a hedge stopped after a few milliseconds would make its source look fast. One in 16 prefetch flights starts with the least-sampled eligible non-`fallback` source, which lets a source recover its rank without delaying a foreground read.
>
> **Hedging.** Only foreground flights hedge, and a flight has at most two concurrent attempts. The hedge delay is the active source's 95th-percentile latency clamped to `HEDGE_DELAY_MIN_MS..=HEDGE_DELAY_MAX_MS`, or `HEDGE_DELAY_DEFAULT_MS` before it has enough samples. Hedges are limited to `HEDGE_BUDGET_PERCENT` of the last 256 foreground flights, with an allowance of 8 at start. Attempts started because another source missed or failed do not consume the budget.
>
> **Saturation.** A source at its concurrency limit is skipped in favor of the next eligible source in the `prefer` and `adaptive` classes. When all are saturated the flight waits. Saturation never activates a `fallback` source. An attempt, including the opening of its stream, fails after `HYDRATION_ATTEMPT_TIMEOUT_MS`. Each such timeout halves the source's concurrency limit, down to 1, and each hit raises it by 1 up to the configured limit. A slow link then carries a few chunks at a time instead of timing out on all of them.
>
> **Rules.** `SpaceConfig.hydration.rules` is evaluated in order and the first rule whose `reader` and `source` both match applies. `max_concurrency` limits each matching source separately. Each daemon takes its own site from its `SpaceGrant` and each peer's site from the grant verified during the peer handshake.
>
> ```json
> {
>   "local_site": "home",
>   "rules": [
>     { "reader": "aws-eu-west-1", "source": "s3", "strategy": "prefer", "max_concurrency": 32 },
>     { "reader": "aws-eu-west-1", "source": "home", "strategy": "fallback" },
>     { "reader": "home", "source": "home", "strategy": "prefer" }
>   ]
> }
> ```
>
> Rules cover chunk payloads only. Snapshots, leases, roots and other control records keep their own access paths. When a chunk cannot be found and at least one source was excluded by `never`, the daemon logs a warning naming the chunk and the excluded sources and increments `policy_blocked_reads` before returning `NFS3ERR_IO`.

### `03-sparse-storage-and-s3.md` → Packlet discovery (Add)

Insert after hydration source selection:

> S3 can serve a chunk once its packlet header is indexed. `kleya-spaced` starts discovery in the background when S3 access is installed: it lists `packlets/` and reads unknown headers with `PACKLET_DISCOVERY_CONCURRENCY` concurrent requests.
>
> A flight never runs its own listing. If its chunk is not indexed, S3 is not yet eligible and the flight uses peers. If no `prefer` or `adaptive` peer can serve it, the flight waits for discovery until its chunk is indexed, the run ends, or `HYDRATION_ATTEMPT_TIMEOUT_MS` passes. The wait takes no place in the source's concurrency limit and records no sample.
>
> - **Miss.** Only a run whose listing began after the flight started can show that S3 does not have the chunk, because the chunk may have been stored after an earlier listing. If the active run is older, the flight requests another. Runs start at most once per `PACKLET_DISCOVERY_INTERVAL_MS`.
> - **Failure.** If the wait times out, or a request of the run fails, S3 counts as failed for that flight, and a `fallback` source may be used. The next run reads only the headers that are still unknown. A full index also counts as a failure and is logged, never as a miss.
>
> A header that is missing or fails verification is logged and skipped without failing the run. When a `Range GET` finds that an indexed packlet no longer exists, the index forgets that packlet and a new run reads the current listing and every header again, because another packlet may hold the same chunk. The flight looks its chunk up once more after that run before S3 counts as having missed. If the chunk is still not found and a packlet is of a key generation that this host does not have, the result is `UnknownKeyId`, not a miss.

### `03-sparse-storage-and-s3.md` → Local cache reclamation (Add)

Insert after packlet discovery:

> The cache holds only chunks that can be fetched again, so any cached chunk may be evicted at any time. It is bounded per Space by `cache_max_gib` and has no age limit.
>
> **Eviction.** When the cache exceeds its limit, one background task evicts to `CACHE_LOW_WATER_PERCENT` of it. The same task runs when free space falls below the reserve. Unread prefetched chunks older than `PREFETCH_PROTECT_SECONDS` go first, oldest first, then all other chunks in least-recently-used order. A foreground read moves a prefetched chunk into the normal order. Serving a chunk to a peer counts as use.
>
> **Accounting.** Sizes and access order are held in memory with a running total, so hits and inserts neither scan nor commit. Access order is persisted in one transaction at least every `CACHE_RECENCY_PERSIST_SECONDS` while it is changing. When an existing store is opened, cache files without a record and records without a file are deleted.
>
> **Free space.** The cache keeps the smaller of `DISK_RESERVE_PERCENT` of its volume and `DISK_RESERVE_BYTES_MAX` free, evicting below its own limit when necessary. If the reserve cannot be met even with an empty cache, new chunks are returned without being stored. The reserve is measured on the volume, so it also holds when several Spaces share a disk.
>
> **Failure.** Caching is best effort. A verified chunk is returned to its readers even when it cannot be stored; the failure is logged and counted in `uncached_chunks`.

### `03-sparse-storage-and-s3.md` → Assumptions and open questions (Add)

Append to **Decisions**:

> - *Hedge rather than always race.* **Start a second source only after the first exceeds its own 95th-percentile latency, within a 10 % budget.** Racing every chunk doubles transfer and competes for the same downlink during bulk hydration.
> - *Measured latency instead of relay detection.* **Rank by observed cost and drop the special case for relayed peers.** A slow relay ranks low from its own samples, without `kleyad` exposing path types.
> - *Free-space reserve instead of a host-wide cache budget.* **Keep `cache_max_gib` per Space and let every daemon respect the same volume reserve.** Each Space runs its own daemon, so a shared budget would need coordination between processes.

### `04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Add)

Append:

> `kleya` signs an optional `site` into each `SpaceGrant`. `kleya space mount` uses `--site`, or `hydration.local_site` when the flag is absent. `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` use only `--site` and otherwise issue an unlabelled grant, because the operator's own site does not describe the Node. The label belongs to the grant, so any of these commands without `--site` removes the label that a Node had if it signs a new grant. An unlabelled member matches only `*` and its endpoint ID. Peers learn a site only from a verified grant, never from `PeerPresence` hints.

### `04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Add)

Insert before the numbered list:

> **Connecting.** After an attach and then every `PEER_REFRESH_SECONDS`, `kleya-spaced` lists `peers/` and reads the records that have changed. It dials every verified peer that has a live grant and the same `key_id` and to which it has no outgoing session, most recently updated first, up to 64 sessions (`OUTBOUND_PEERS_MAX`). Dialing runs in the background and delays neither the attach nor a read. A peer that does not answer is tried again at the next refresh. A host fetches only over sessions that it dialed, so two hosts may hold one session in each direction; `online_peers` counts them as one peer.

Append to the role-tagged stream list:

> - Opening a stream (`BusRequest::OpenStream` through claim) always runs to completion in a daemon-owned task, even when the requester has gone away; an unwanted stream is then dropped. Cancelling midway would leave a `StreamReady` reply queued on the shared session socket for the next caller. Once claimed, a stream can be cancelled at any time by dropping it. An open that fails partway, or takes longer than `HYDRATION_ATTEMPT_TIMEOUT_MS`, ends the peer session, because its reply could still arrive. The next refresh dials the peer again.

### `05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Add)

> - **Concurrent dispatch.** Each connection serves up to `NFS_INFLIGHT_RPCS_MAX` RPCs concurrently and writes each reply as a whole record when it is ready, so replies may be out of request order and match by XID. At the limit the server stops reading from the socket. At most `NFS_COLD_RPCS_MAX` of them may wait for the store, a peer or an inode lock. A further RPC that would have to wait returns `NFS3ERR_JUKEBOX` at once and changes nothing, while the flights it has joined or started continue. Warm reads and metadata calls therefore proceed however many cold reads wait.
> - **Per-inode mutation ordering.** `WRITE3`, `SETATTR3` and size-setting `CREATE3` hold an async per-inode lock from the check for local extents through commit. A mutation that has waited for the lock or for chunks reloads the inode and repeats its lease, permission and `ctime` checks before it changes anything; `CREATE3` also looks the name up again, and starts over if it now names another inode. Hydrating a remote file writes the local extents, then persists `has_upper_extents` under `meta_lock` if the inode still exists. If the file was removed meanwhile, it deletes those extents and the mutation returns `NFS3ERR_STALE`. A mutation whose hydration fails returns that error, `CREATE3` included, and changes nothing. Lock order is inode lock, then `meta_lock`; `meta_lock` is never held across an await, and nothing waits between the first change of a mutation and its commit.
> - **Disk space.** `FSSTAT3` reports the size of the volume holding the local store and counts evictable cache as free. A mutation that runs out of space evicts cached chunks and retries once, then returns `NFS3ERR_NOSPC`.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

Replace the cold-chunk row:

> | Cold chunk `READ3` miss | Retry eligible sources with backoff from 50 ms to 1 s, timed from the start of the chunk's first flight; return `NFS3ERR_JUKEBOX` on failure during the first `5 s`, then `NFS3ERR_IO` at `15 s`. While a packlet discovery run is still reading headers, a chunk that is not indexed returns `NFS3ERR_JUKEBOX` instead of `NFS3ERR_IO`, because it may still be found. Other RPCs on the connection stay responsive | Next `open()` / `read()` hydrates normally |

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Add `[--site <label>]` to `kleya space mount` and `kleya space attach`, and append:

> Rules are edited in `SpaceConfig` and take effect at the next `mount` or `attach`, which deliver the configuration to the daemon. `kleya space status` lists each hydration source with its site, strategy, hit and failure counts, hedge wins and latency, followed by cache use, limit and evictions; `--json` carries the same data under `hydration`. A suspended Space lists no sources and still reports its cache.

### `02-cli-surface.md` → Subcommands (Modify)

In the `kleya launch` synopsis, add `[--site LABEL]` at the end of the Space group. `kleya node harness --space` takes `--site LABEL` too. `--site` without `--space` is a usage error.

### `08-testing.md` → Regression coverage (Add)

> - Verify Spaces hydration: a stalled cold read does not delay a warm read on the same connection; concurrent readers of one chunk cause one fetch; a miss from the faster source does not beat a hit from the slower one; a cancelled hedge leaves the peer session usable; warm reads proceed while `NFS_COLD_RPCS_MAX` cold reads wait; concurrent writes to an unhydrated file both survive; a file removed, or a workspace fenced, during the hydration for a write is not changed; a `CREATE3` whose hydration fails changes nothing; a chunk stored after a discovery run has listed is still found; a source that times out on 16 concurrent chunks completes them at a lower concurrency; two attached daemons connect without help and fetch from each other; `never` produces a logged, counted failure; eviction stops at the low-water mark; read-ahead does not evict recently read chunks; and with a full disk, cold reads succeed and writes return `NFS3ERR_NOSPC`.

---

## Type changes

`SpaceConfig`, `SpaceGrant` and the `status` variant of `SpaceIpcResponse` gain an optional property each; their other properties are unchanged and omitted here. A daemon without a grant since it started has no `hydration` to report. Today it does not answer `status` at all; with the [durability change](2026-12-23-spaces_durability.md) it does if it has a retained store.

```json
{
  "$comment": "Fragment for 2026-12-23-spaces_hydration. Folds into spaces canonical-types.schema.json on merge.",
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "SiteLabel": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
      "maxLength": 63,
      "not": { "const": "s3" }
    },
    "HydrationStrategy": { "enum": ["adaptive", "prefer", "fallback", "never"] },
    "HydrationReader": {
      "anyOf": [
        { "const": "*" },
        { "$ref": "#/$defs/SiteLabel" },
        { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
      ]
    },
    "HydrationSource": {
      "anyOf": [{ "const": "s3" }, { "$ref": "#/$defs/HydrationReader" }]
    },
    "HydrationRule": {
      "type": "object",
      "additionalProperties": false,
      "required": ["reader", "source", "strategy"],
      "properties": {
        "reader": { "$ref": "#/$defs/HydrationReader" },
        "source": { "$ref": "#/$defs/HydrationSource" },
        "strategy": { "$ref": "#/$defs/HydrationStrategy" },
        "max_concurrency": { "type": "integer", "minimum": 1, "maximum": 64, "default": 16 }
      },
      "if": { "required": ["strategy"], "properties": { "strategy": { "const": "never" } } },
      "then": { "not": { "required": ["max_concurrency"] } }
    },
    "HydrationPolicy": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "local_site": { "$ref": "#/$defs/SiteLabel" },
        "rules": {
          "type": "array",
          "maxItems": 64,
          "default": [],
          "items": { "$ref": "#/$defs/HydrationRule" }
        }
      }
    },
    "HydrationSourceStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["source", "strategy", "inflight", "hits", "misses", "failures", "hedge_wins"],
      "properties": {
        "source": {
          "anyOf": [
            { "const": "s3" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
          ]
        },
        "site": { "$ref": "#/$defs/SiteLabel" },
        "strategy": { "$ref": "#/$defs/HydrationStrategy" },
        "inflight": { "type": "integer", "minimum": 0 },
        "hits": { "type": "integer", "minimum": 0 },
        "misses": { "type": "integer", "minimum": 0 },
        "failures": { "type": "integer", "minimum": 0 },
        "hedge_wins": { "type": "integer", "minimum": 0 },
        "latency_p50_ms": { "type": "integer", "minimum": 0 },
        "latency_p95_ms": { "type": "integer", "minimum": 0 }
      }
    },
    "CacheStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["used_bytes", "limit_bytes", "evicted_chunks", "uncached_chunks"],
      "properties": {
        "used_bytes": { "type": "integer", "minimum": 0 },
        "limit_bytes": { "type": "integer", "minimum": 1 },
        "evicted_chunks": { "type": "integer", "minimum": 0 },
        "uncached_chunks": { "type": "integer", "minimum": 0 }
      }
    },
    "HydrationStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["sources", "policy_blocked_reads", "cache"],
      "properties": {
        "cache": { "$ref": "#/$defs/CacheStatus" },
        "site": { "$ref": "#/$defs/SiteLabel" },
        "sources": { "type": "array", "items": { "$ref": "#/$defs/HydrationSourceStatus" } },
        "policy_blocked_reads": { "type": "integer", "minimum": 0 }
      }
    },
    "SpaceConfig": {
      "$comment": "Add this optional property; omit it when unset.",
      "properties": { "hydration": { "$ref": "#/$defs/HydrationPolicy" } }
    },
    "SpaceGrant": {
      "$comment": "Add this optional property; omit it from the signed CBOR body when unset.",
      "properties": { "site": { "$ref": "#/$defs/SiteLabel" } }
    },
    "SpaceIpcResponse": {
      "$comment": "Add this optional property to the status variant only.",
      "properties": { "hydration": { "$ref": "#/$defs/HydrationStatus" } }
    }
  }
}
```

---

## Implementation notes

Deliver in this order. Each step is independently testable and useful without the later ones.

1. **Close the write race.** `materialize_remote_if_needed` (`crates/space-nfs/src/vfs.rs:1052`) writes the remote content into local extents outside `meta_lock` and sets `has_upper_extents` only on the caller's copy. Two concurrent first writes can let one mutation's hydration overwrite the other's data. Add the per-inode lock before enabling concurrent dispatch; it affects `write`, `setattr` and `create` in the same file. `create` also ignores a failed hydration and then marks the file as local, which turns its content into zeros. Use a read-write lock: this change takes only the exclusive mode, and durability adds shared holders. [Durable Spaces edits](2026-12-23-spaces_durability.md) needs this step. The rest of this list can land before or after it.
2. **Concurrent dispatch.** Rework `serve_connection` (`crates/space-nfs/src/server.rs:238`) into a reader, bounded handler tasks and a single reply writer. A client that disconnects drops its waiting handlers but not shared flights; a handler waits only before it changes anything. A shutdown cancels only the waiting handlers and lets the others finish, as [teardown](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) requires.
3. **Cache accounting and eviction.** Replace the per-call transactions in `record_lru` and the table scan in `evict_lru_if_needed` (`crates/space-nfs/src/storage.rs:771`) with the in-memory index. Return the fetched bytes when `put_cached_chunk` fails in `hydrate_chunk` (`vfs.rs:913` and `:943`), and do not fail a flush for that reason (`crates/space-daemon/src/snapshot_sync.rs:275`). Add `NoSpc = 28` to `NfsStat3`, and replace the constants in the `FSSTAT` handler (`server.rs:847`). `space-nfs` needs `nix` with its `fs` feature for `statvfs`, and `map_redb` turns every `redb` error into text, so keep the I/O error kind to recognise a full disk. Do this before parallel fetches, which multiply insert rate.
4. **Flights and parallel chunks.** Put the flight map in `SpaceVfs` around `hydrate_chunk` (`vfs.rs:901`), and fetch the slices of `read_remote_payload` (`vfs.rs:1010`) concurrently in file order. Extend `ChunkHydrator::fetch_chunk` with a foreground or prefetch intent that can be raised while the fetch runs. Replace the fixed 50 ms retry loop. `read_outside_carry_set` (`crates/space-daemon/src/snapshot_sync.rs:327`) calls the hydrator directly; route it through the flights.
5. **Packlet discovery.** Split listing out of `PackletIndex::fetch_or_discover` (`crates/space-daemon/src/hydrate.rs:188`) into a shared background run started where `set_s3` is called (`service/attach.rs:498`). It takes over the work of the `discovery` lock and `Known::start_again`, whose tests must keep passing.
6. **Cancellation-safe opens.** `PeerClient::open` (`crates/space-daemon/src/mesh.rs:142`) awaits `open_bi` (`bus.rs:250`) under the session mutex. Run it in a spawned task that owns an `Arc` of the session. Hedging depends on this.
7. **Peer connections.** Nothing outside the tests calls `SpaceDaemon::connect_peer` (`crates/space-daemon/src/service.rs:426`). Add the refresh task, which starts where `join_mesh` runs and stops on teardown, and make `online_peer_count` (`mesh.rs:330`) count endpoints instead of sessions.
8. **Selection and hedging.** Write ranking, sampling, budget and rule matching as pure logic in a new `space-core` module that takes explicit timestamps, and drive it from `MeshHydrator`. Use `HYDRATION_ATTEMPT_TIMEOUT_MS` for chunks; `FETCH_TIMEOUT` (30 s) stays for snapshots.
9. **Policy, grants and CLI.** Add the types beside `SpaceConfig` (`crates/space-core/src/model/records.rs:197`), include `site` in `SpaceGrantBody` (`crypto/records.rs:285`) for signing and verification, and add `--site` in `clap_args.rs`. `attach_remote_space` (`crates/kleya-cli/src/space.rs:1016`) also serves `launch` and `harness`. `build_attach_grant_request` (`space.rs:1038`) already sends the whole `SpaceConfig`.
10. **Read-ahead and status.** Add these last; read-ahead is only useful once fetches are parallel.

New bounds go in the owning crate's `limits.rs`: `NFS_*` in `space-nfs`, and the others from `01-domain-model.md` in `space-core`. The inline numbers under source selection (failure count and cooldown, exploration ratio, hedge window and allowance, hit-rate floor) also become named constants. Add the new validators to [`.mutants.toml`](../../../.mutants.toml), and test every bound at `limit - 1`, `limit` and `limit + 1`.

Measure cold sequential, cold random and warm throughput before step 1 and after steps 3, 4 and 8, so the effect of each is known.

---

## What was built differently

- **Dispatch (H2).** On macOS the server holds replies instead of sending `NFS3ERR_JUKEBOX`.
- **Chunks.** The chunker made chunks of about 25 KiB. Its masks were corrected, and chunks now average 64 KiB as specified.
- **Discovery (H6).** `PACKLET_DISCOVERY_CONCURRENCY` is 64 and not 16.
- **Selection (H4).** A source that is not known yet is tried beside a prefetch and not in its place. A request waits for the best source when that has no free place, unless another one is likely to be faster. After a peer has failed, S3 is asked at once.
- **Slow links (H5).** An attempt ends after 5 seconds without a byte and after 30 seconds in all. The number of requests for each source adapts.
- **Small files.** Chunks that are close to each other in a packlet are fetched with one request, and prefetch goes on while a directory is being read.
- **Waiting writes.** A write that waits only for the lock of its file does not count as cold. Linux otherwise waited 5 seconds for about every 8 MiB of a large file.

---

## Experiments

**Results** were added on 2026-12-25. *Shared machine* means a Linux server (x86_64, 32 or 64 cores, Amazon Linux 2023) on which other builds ran at the same time, so its times are upper limits rather than what a quiet machine gives. *Simulated* means a paused clock: the connection counts and the processor takes no time. Where the shipped rules differ from this document, the [canonical pages](../../spaces/README.md) apply.

Each experiment tests something that this change relies on and that nobody has measured. It states a premise, an objective that is either achieved or not, and what follows in each case. Run it before the step that it names. Then record the date, the environment and the measurements under it, and change the spec as the result requires. If a result falls between the cases, the objective is not achieved. **Basis** says where each threshold comes from: a *rule* that allows no failure, a *calculation* from the design, a *measurement*, or a *choice* about what users should accept. Change a threshold before its experiment runs, not after.

Latencies are judged at the 99th percentile, from at least 1,000 samples. Success rates are judged at 99 %: 300 passes without a failure show that with 95 % confidence. Measurements marked 2026-12-23 were made on one Apple laptop and on the history of this repository, so they show the order of magnitude and are repeated in the experiment.

### H1. NFS clients and concurrent replies

- **Before:** step 2.
- **Premise:** The NFSv3 clients of macOS and Linux keep several requests outstanding on one connection and accept replies in any order.
- **Objective:** On both systems, with one `READ` held for 3 seconds, at least 8 other requests are outstanding at once, warm reads have a 99th percentile of at most 10 ms, and 10,000 reordered replies cause no error, reconnect or wrong data.
- **Basis:** Rule for errors and wrong data. Choice for the rest: a warm read is a local decryption, so 10 ms leaves room for the round trip through the kernel. 8 is the smallest number of requests that makes concurrent dispatch worthwhile.
- **Method:** Serve a scripted file system from `space-nfs`, over the Unix socket on macOS and TCP on Linux, with the mount options of the spec. Delay one reply and shuffle the others. Read with several processes.
- **Achieved:** Build step 2 as written.
- **Not achieved:** If a client sends few requests at once, mount with more connections where the client supports it (`nconnect` on Linux) and test again. If a client rejects reordered replies, send replies in request order on that system and keep the parallel flights. State there that a cold read delays warm ones.
- **Result:** **Achieved on both systems.** Measured on 2026-12-23 with a proxy that reorders the replies of the real server. On Linux 6.18, up to 222 requests were outstanding, and warm reads beside the held one had a 99th percentile of 1.3 ms; a repeat on another machine gave 275 and 6.4 ms. On macOS (three CI runners) it was 45 to 46 requests and 2.2 to 3.6 ms. More than 10,000 replies out of order caused no error, reconnect or wrong data.

### H2. `NFS3ERR_JUKEBOX` in the client

- **Before:** step 4, durability step 6 and claims in shared publication.
- **Premise:** Both clients answer `NFS3ERR_JUKEBOX` by repeating the request, and the application sees only a delay.
- **Objective:** For `READ`, `WRITE` and exclusive `CREATE`, 300 of 300 operations that get `NFS3ERR_JUKEBOX` for 5 and for 15 seconds succeed on both systems without an error in the application, and the 99th percentile of the time from the first good reply to the end is at most 10 seconds.
- **Basis:** Calculation: 5 and 15 seconds are `COLD_READ_JUKEBOX_SECONDS` and `COLD_READ_TIMEOUT_SECONDS`. The 10 seconds are a choice, about twice the interval at which a client is expected to repeat.
- **Method:** Use the scripted server of H1. Record the interval between repeats.
- **Achieved:** Keep the use of `NFS3ERR_JUKEBOX` in all three changes.
- **Not achieved:** For each operation and system that fails, hold the reply in the server, within `NFS_COLD_RPCS_MAX`, in place of `NFS3ERR_JUKEBOX`. If the interval between repeats is the problem, hold it only for the first 5 seconds.
- **Result:** **Achieved on Linux, not on macOS.** On 2026-12-23, Linux repeated each request every 5 seconds, and all 1,800 operations ended at most 5.0 seconds (99th percentile) after they could succeed. macOS repeats after 4, 8 and 16 seconds. All operations succeeded in a run with enough time, but up to 15.9 seconds late, over the goal of 10. As the plan says, `kleya-spaced` therefore holds the reply on macOS instead of sending `NFS3ERR_JUKEBOX`. Requests held for 15 seconds were then answered there without a reconnect.

### H3. Cost of opening a stream

- **Before:** step 8.
- **Premise:** Opening a stream through local `kleyad` is cheap compared with a round trip, so opening them one after another for each peer does not limit throughput.
- **Objective:** With 16 concurrent requests to one peer, opens reach at least 320 a second and have a 99th percentile of at most 10 ms.
- **Basis:** Calculation: 16 requests at a round trip of 50 ms need 320 opens a second. At the 99th percentile, 10 ms adds a fifth to such a round trip.
- **Method:** Two real `kleyad` daemons on loopback, with 50 ms of delay added between them. Measure opens alone and with chunks of 64 KiB.
- **Achieved:** Keep one chunk for each request and one open at a time.
- **Not achieved:** Allow several opens at once on a session, matched by an identifier. If that is still too slow, request several digests in one `FETCH_CHUNKS`, and change the Decision *One chunk per peer request*.
- **Result:** **Achieved in 12 of 13 runs.** Measured on 2026-12-23 and 2026-12-24 with two `kleyad` and a round trip of 50 ms. With 16 requests that each keep their stream for 45 ms, opens reached 323 to 344 a second with a 99th percentile of 1.6 to 2.7 ms. One run had 23.8 ms for a reason that is not known. Requests that keep it for exactly 50 ms cannot offer 320 a second. The limit is `AUTHENTICATED_STREAMS_MAX` (100 streams for each connection), not the exchange with `kleyad`, which does 15,000 a second. So one chunk for each request and one open at a time were kept.

### H4. Adaptive selection and its limits

- **Before:** release of step 8.
- **Premise:** Ranking by measured cost with a budget for hedges is close to the best single source everywhere, with the limits given in this change.
- **Objective:** After the first 64 chunks, the 99th percentile of foreground chunk latency is at most 1.1 times that of the best single source in each profile: a peer on the LAN, S3 in the same region, and a throttled relay. If the best source stalls for 2 seconds on 2 % of requests, the 99th percentile is at most 300 ms, and at most 1.2 seconds if it stalls on 5 %, with normal requests at 50 ms.
- **Basis:** Calculation for hedging: without it, the 99th percentile is the stall of 2 seconds. With it, a chunk waits for the hedge delay and one more request. The delay is near 100 ms if 2 % stall. If 5 % stall, the 95th percentile itself is a stall, and the delay reaches its limit of 1 second. Choice for ranking: only prefetch explores other sources, so foreground reads should lose little.
- **Method:** Replay recorded access patterns (a build, `git status`, a sequential read) against simulated sources first, then against real ones. Change one limit at a time. Assert that hedges stay within `HEDGE_BUDGET_PERCENT`; that is a test of the code, not of the design. A run against a real bucket creates billed resources and needs the owner's approval first.
- **Achieved:** Fix the limits at the values that were measured, and record them here.
- **Not achieved:** If no values meet the objective for ranking, use the order peers, then S3, and leave the rest to rules. If only hedging fails, remove it and keep the ranking.
- **Result:** **Achieved in simulation after two changes, missed in part with real sources.** As first specified, the 99th percentile was 2.2 to 24 times that of the best single source, because foreground reads joined prefetches that were trying a slow source, and because a full source was skipped for a much slower one. With the [shipped rules](#what-was-built-differently) (2026-12-24, simulated):
  - *Ranking:* at most 1.03 times that of the best source in nine cases, with recorded traces of `git status` and a build, and a sequential read.
  - *Stalls:* 115 ms if 2 % of requests stall, 122 ms if 5 % do.
  - *Limits:* changing one at a time gave nothing better, so they stayed as they are.
  - *Real sources (S3, R2 and a second daemon):* met with a near peer. Missed in short runs with a distant peer (1.08 to 1.36 times), because it is asked first until both sources are measured.

### H5. Slow links

- **Before:** release of step 8.
- **Premise:** Halving the concurrency of a source after a timeout lets a slow link make progress with `HYDRATION_ATTEMPT_TIMEOUT_MS` at 5 seconds.
- **Objective:** At 1 Mbit/s with a round trip of 200 ms and one source, chunks of a sequential read of 64 MiB have a 99th percentile of at most 10 seconds from request to arrival, and none returns `NFS3ERR_IO`.
- **Basis:** Calculation: a chunk of 64 KiB takes about 0.5 seconds at 1 Mbit/s, so four at once take about 2 seconds. 10 seconds leave a third of `COLD_READ_TIMEOUT_SECONDS` unused.
- **Method:** Shape the traffic between two daemons. Repeat at 0.5 and 5 Mbit/s to find where it stops working.
- **Achieved:** Keep the timeout, and document the slowest link that works.
- **Not achieved:** Time an attempt by progress: end it after 5 seconds without a byte, not after 5 seconds in total.
- **Result:** **Missed as specified, achieved after the change that the plan names.** On 2026-12-24, simulated, the 99th percentile was 13.7 seconds with 5 seconds for a whole attempt. An attempt now ends after 5 seconds without a byte. That gave 8.6 seconds in simulation and 7.0 seconds between two real daemons at 1 Mbit/s, without an error. At 500 kbit/s it does not work: 33.6 seconds and 100 failed reads. The slowest link that works is documented as 1 Mbit/s.

### H6. Time to discover packlets

- **Before:** step 5.
- **Premise:** Reading every packlet header after a start is fast enough, because chunks come from peers meanwhile and reads return `NFS3ERR_JUKEBOX` at worst.
- **Objective:** For 50 GiB in packlets of 8 MiB (6,400 packlets, 12,800 requests), 99 of 100 simulated runs end within 60 seconds at a round trip of 50 ms, and three runs in the same region as a real bucket each end within 15 seconds.
- **Basis:** Calculation: 12,800 requests, 16 at a time, take 40 seconds at 50 ms and 12 seconds at 15 ms. The rest is headroom for slow requests.
- **Method:** Generate the packlets in a local store with added delay, then repeat with a real bucket. A run against a real bucket creates billed resources and needs the owner's approval first.
- **Achieved:** Keep the index in memory.
- **Not achieved:** Raise `PACKLET_DISCOVERY_CONCURRENCY` to 64 and repeat. If that fails too, propose the change that keeps the index in the local store, and reverse the Decision *The packlet index stays in memory*.
- **Result:** **Missed on S3 with 16 requests at once, achieved with 64.** Measured on 2026-12-23 and 2026-12-24 with 6,400 packlets. The goals are 60 seconds simulated and 15 on S3.

  | At once | Simulated, 50 ms, longest of 100 runs | With 1 % slow requests and jitter, longest | S3, same region |
  |---|---|---|---|
  | 16 | 40.4 s | 58.9 s | 19.6 to 19.9 s |
  | 64 | 10.3 s | 16.3 s | 5.2 to 5.7 s |

  `PACKLET_DISCOVERY_CONCURRENCY` is therefore 64, and the index stays in memory. The packlets in S3 had complete headers but little content, which discovery does not read.

### H7. Memory for the cache index

- **Before:** step 3.
- **Premise:** The in-memory cache index takes about 100 bytes for each chunk.
- **Objective:** With 330,000 chunks, the default 20 GiB, resident memory grows by at most 50 MB, and opening the store has a 99th percentile of at most 2 seconds over 1,000 runs.
- **Basis:** Calculation: 330,000 chunks at 100 bytes are 33 MB; the rest is overhead of the allocator. The 2 seconds are a choice.
- **Method:** Fill a store with synthetic records and measure the process before and after opening it.
- **Achieved:** Keep the index in memory, and replace the estimate under Assumptions with the measurement.
- **Not achieved:** Keep only digest prefixes and access order in memory and read the rest from `redb`.
- **Result:** **Achieved.** On 2026-12-23, 330,000 chunks took 40.5 to 41.7 MB (122 to 126 bytes for each chunk), and opening the store had a 99th percentile of 763 ms, and of 431 ms on a quiet machine. A cache with more and smaller chunks takes more: 850,000 took 94 MB and 2.8 seconds.

### H8. First write to a remote file

- **Before:** merge of this change.
- **Premise:** Hydrating a whole file on its first write is acceptable once chunks are fetched in parallel.
- **Objective:** At 100 Mbit/s and a round trip of 50 ms, first writes to remote files of up to 1 MiB have a 99th percentile of at most 250 ms. Larger files hydrate at 80 % of the bandwidth or more. In recorded sessions of an editor, an agent and a build, at most 1 % of first writes are to files over 1 MiB, and none returns an error.
- **Basis:** Measurement (2026-12-23): of 1,322 changes to existing files in this repository, the 99th percentile of file size is 135 KB, about 11 ms at 100 Mbit/s. Two round trips and a hedge make up most of the 250 ms. For larger files the size decides, so the objective is a rate.
- **Method:** Log size, offset and duration of each first write during one working day for each kind of session.
- **Achieved:** Keep whole-file hydration.
- **Not achieved:** Propose copy-on-write by extent as a separate change, with the recorded sizes as its motivation.
- **Result:** **Achieved up to 1 MiB, missed for larger files.** Measured on 2026-12-24 between two daemons, without a kernel mount. 1,000 first writes to files of 8 KiB to 1 MiB had a 99th percentile of 139 ms. Files of 4 to 64 MiB were hydrated at 64.5 to 82 Mbit/s of 100, where the goal was 80. More chunks at once would miss H5. The consequence is a separate change, copy-on-write by extent, which has not been written yet. **Not run:** recorded sessions of an editor, an agent and a build, so how often such files are written first is not known.

---

## Merge plan

1. Apply each `Proposed changes` block to its canonical page and set that page's `**Date:**` to the merge date. If the [durability change](2026-12-23-spaces_durability.md) has merged, *Per-inode mutation ordering* is there already.
2. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json), merging the three partial entries into the existing definitions.
3. Confirm the user documentation and packaged skill listed above match the shipped flags and fields.
4. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
5. Move the entry in [`.specs/README.md`](../../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- NFSv3 clients on macOS and Linux send multiple outstanding RPCs on one connection and accept replies in any order ([H1](#h1-nfs-clients-and-concurrent-replies)).
- Opening a stream through local `kleyad` is cheap relative to a WAN round trip, so serialized opens per peer do not limit throughput ([H3](#h3-cost-of-opening-a-stream)).
- The in-memory cache index takes about 100 bytes for each chunk, or some 30 MB for the default `cache_max_gib` of 20 ([H7](#h7-memory-for-the-cache-index)).
- Discovery makes two small requests for each packlet, about 262,000 for 1 TiB. Until it has read a packlet's header, the chunks in that packlet come only from peers ([H6](#h6-time-to-discover-packlets)).

**Decisions**

- *Adaptive by default.* **Rules override measurement; they do not replace it.** Fixed bandwidth figures go stale when a laptop changes networks.
- *Rules name both ends.* **Match on (reader, source).** One `SpaceConfig` is copied unchanged to every member, so a source-only rule would impose the operator's view of the network on each Node.
- *Signed site labels.* **Carry `site` in `SpaceGrant`.** Endpoint IDs change when a cloud Node is replaced, and self-declared labels would let a member choose how others treat it.
- *No separate default strategy.* **Unmatched sources are `adaptive`; a final `*` rule changes that.** Avoids two ways to express the same thing.
- *No `race` strategy.* **`prefer` with hedging covers the latency case.** Adding `race` waits for measurements that show a need.
- *`never` is a reader preference, not access control.* **It stops this reader using a source; it does not stop a peer serving others.** Access remains governed by `SpaceGrant`.
- *One chunk per peer request.* **Keep single-digest `FETCH_CHUNKS` requests for hydration.** Batches would tie the fate of many chunks to one stream and complicate hedging.
- *The packlet index stays in memory.* **Keep `PACKLET_INDEX_ENTRIES_MAX` at 1,000,000 chunks and rebuild the index after a restart.** That covers about 61 GiB of large files, and less with many small ones. In a larger Space, some chunks cannot be read from S3. Moving the index to the local store is a separate change, to be proposed when a Space comes near that size or if [H6](#h6-time-to-discover-packlets) fails.
- *Clean break.* **Add fields without version negotiation.** Kleya is pre-release. Unlabelled grants keep their current encoding, but older builds reject labelled grants and configurations with `hydration`, so all members upgrade together.

**Open questions**

- Should a first write to a large remote file copy only the extents that it changes ([H8](#h8-first-write-to-a-remote-file))? That is to be proposed as a change of its own.

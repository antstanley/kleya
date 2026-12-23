# Change: Parallel, adaptive and configurable Spaces hydration

**Status:** Proposed · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

`kleya-spaced` will hydrate chunks concurrently instead of one at a time, choose between peers and S3 from measured performance, start a second source when the first is slow, and read ahead on sequential access. The local chunk cache will evict in batches, protect free disk space and never fail a read because a chunk could not be stored. Operators will be able to override source selection with per-(reader, source) rules in `SpaceConfig`, matched on a root-signed `site` label carried by `SpaceGrant`.

---

## Motivation

Cold reads are serial at every level. `serve_connection` finishes one RPC before reading the next, `read_remote_payload` awaits one chunk at a time, directory prefetch fetches its batch in order, and `MeshHydrator::fetch_chunk` tries each peer in turn before S3. One slow chunk therefore stalls every process using the mount, and throughput is limited to one chunk per round trip whatever bandwidth is available.

Source order is also fixed. The best source depends on where the reader and the source are: an EC2 Node beside its bucket should read S3 before an operator laptop, while that laptop may prefer a LAN peer. [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md#hydration-and-locality-prefetch-flow) already specifies S3 over a throttled relay, but the code always tries peers first. Measurement can rank speed; only the operator knows cost and intent, so both are needed.

The local cache would limit any gain. Every hit commits a `redb` transaction, every insert scans the whole LRU table, and eviction stops exactly at the limit, so a full cache evicts on nearly every insert. A failed cache write also fails the read that fetched the chunk, and `FSSTAT3` always reports 1 TiB half free, so a full disk appears only as `NFS3ERR_IO`.

This change covers clean, re-fetchable chunks. Uploading, reclaiming and recovering local edits is [Durable Spaces edits](2026-12-23-spaces_durability.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `SiteLabel`, `HydrationStrategy`, hydration limits, `HydrationPolicy`; extend `SpaceConfig`, `SpaceGrant` and the byte-range query pattern |
| [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Replace the hydration flow; add source selection, rules, packlet discovery, read-ahead and local cache reclamation sections |
| [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Bind `site` into `SpaceGrant`; define cancellation-safe stream opening |
| [`05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Add concurrent RPC dispatch, per-inode mutation ordering and disk-space reporting; clarify the cold-read row |
| [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `--site`; add hydration and cache statistics to `Status` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--site` to `kleya launch` |
| [`08-testing.md`](../08-testing.md) | Add hydration regression coverage |
| [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md) and [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md).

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
> | `PACKLET_DISCOVERY_CONCURRENCY` | `16` | Concurrent packlet header reads |
> | `PACKLET_DISCOVERY_INTERVAL_MS` | `1_000` | Minimum gap between S3 packlet listings |
> | `NFS_INFLIGHT_RPCS_MAX` | `32` | Concurrent RPCs per NFS connection |
> | `CACHE_LOW_WATER_PERCENT` | `90` | Share of `cache_max_gib` that eviction reduces the cache to |
> | `CACHE_RECENCY_PERSIST_SECONDS` | `10` | Maximum age of unpersisted access order |
> | `PREFETCH_PROTECT_SECONDS` | `60` | Time an unread prefetched chunk is protected from early eviction |
> | `DISK_RESERVE_PERCENT` / `DISK_RESERVE_BYTES_MAX` | `5` / `10_737_418_240` | Free space the cache leaves on its volume: the smaller of the two |

Append to the compile-time assertion list:

> `HYDRATION_PREFETCH_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX`, `HYDRATION_SOURCE_CONCURRENCY_DEFAULT <= HYDRATION_SOURCE_CONCURRENCY_MAX`, `HYDRATION_SAMPLES_MIN < HYDRATION_SAMPLES_MAX`, `HEDGE_DELAY_MIN_MS < HEDGE_DELAY_DEFAULT_MS`, `HEDGE_DELAY_DEFAULT_MS < HEDGE_DELAY_MAX_MS`, `HEDGE_DELAY_MAX_MS < HYDRATION_ATTEMPT_TIMEOUT_MS`, `HYDRATION_ATTEMPT_TIMEOUT_MS < COLD_READ_TIMEOUT_SECONDS * 1_000`, `READAHEAD_CHUNKS_MIN < READAHEAD_CHUNKS_MAX` and `CACHE_LOW_WATER_PERCENT < 100`.

### `01-domain-model.md` → Entities (Modify)

Append to `SpaceConfig`:

> An optional `hydration` (`HydrationPolicy`) holds source rules.

Append to `SpaceGrant`:

> An optional `site` (`SiteLabel`) names the member's network location. It is covered by the root signature and never affects authorization.

Add:

> - **`HydrationPolicy` & `HydrationRule`** — operator overrides for chunk source selection. The policy holds an optional `local_site` (`SiteLabel` signed into the grant by a local `kleya space mount`) and an ordered `rules` list. Each rule holds a `reader` selector, a `source` selector, a `strategy` and an optional `max_concurrency`. A selector is `*`, a `SiteLabel` or an `IrohEndpointId`; a source selector may also be `s3`.

### `01-domain-model.md` → Required query patterns (Modify)

> | Hydrate file byte range | Local upper extent -> local NVMe chunk LRU -> shared chunk flight over ranked peers (`FETCH_CHUNKS`) and S3 (`PackletHeader` offset + `Range GET`) | `NFSPROC3_READ` |

### `03-sparse-storage-and-s3.md` → Hydration and locality prefetch flow (Modify)

Replace the section body:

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
> **Flights.** At most one flight exists per `Blake3Digest`; reads, prefetch and read-ahead for the same chunk share it. A flight is owned by the daemon rather than the RPC that started it, so it survives a client retry. It ends at the first verified chunk, when every eligible source has missed or failed, or at `COLD_READ_TIMEOUT_SECONDS`. Unmount, grant expiry and revocation abort all flights, and an aborted flight never writes to the cache. A flush that has to read a chunk outside its carry set uses the same flights.
>
> **Verification.** Both sources verify `blake3(plaintext) == digest` before a chunk can win. "Not found", an error or a failed verification never completes a flight while another eligible source remains.
>
> **Concurrency.** A daemon runs at most `HYDRATION_INFLIGHT_CHUNKS_MAX` flights. Prefetch and read-ahead hold at most `HYDRATION_PREFETCH_INFLIGHT_MAX`, so they cannot starve foreground reads. A foreground read that joins a prefetch flight promotes it to foreground.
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
> **Samples.** Each source retains up to `HYDRATION_SAMPLES_MAX` outcomes younger than `HYDRATION_SAMPLE_TTL_SECONDS`. Hits record latency. Misses count toward hit rate only. A cancelled attempt records its elapsed time as latency, so a source that keeps losing still accumulates evidence of being slow. One in 16 prefetch flights starts with the least-sampled eligible non-`fallback` source, which lets a source recover its rank without delaying a foreground read.
>
> **Hedging.** Only foreground flights hedge, and a flight has at most two concurrent attempts. The hedge delay is the active source's 95th-percentile latency clamped to `HEDGE_DELAY_MIN_MS..=HEDGE_DELAY_MAX_MS`, or `HEDGE_DELAY_DEFAULT_MS` before it has enough samples. Hedges are limited to `HEDGE_BUDGET_PERCENT` of the last 256 foreground flights, with an allowance of 8 at start. Attempts started because another source missed or failed do not consume the budget.
>
> **Saturation.** A source at its concurrency limit is skipped in favor of the next eligible source in the `prefer` and `adaptive` classes. When all are saturated the flight waits. Saturation never activates a `fallback` source.
>
> **Rules.** `SpaceConfig.hydration.rules` is evaluated in order and the first rule whose `reader` and `source` both match applies. Each daemon takes its own site from its `SpaceGrant` and each peer's site from the grant verified during the peer handshake.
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
> A flight never runs its own listing. If its chunk is not indexed, S3 is not yet eligible and the flight uses peers; if no peer can serve it, the flight waits on the shared discovery run. An unindexed chunk with no run active requests one, at most once per `PACKLET_DISCOVERY_INTERVAL_MS`. A header that is missing or fails verification is logged and skipped without failing the run. When a `Range GET` finds that an indexed packlet no longer exists, the index forgets that packlet and a new run reads the current listing and every header again, because another packlet may hold the same chunk. The flight looks its chunk up once more after that run before S3 counts as having missed. If the chunk is still not found and a packlet is of a key generation that this host does not have, the result is `UnknownKeyId`, not a miss.
>
> This replaces the paragraph after the flow diagram that describes a listing made by the read itself.

### `03-sparse-storage-and-s3.md` → Local cache reclamation (Add)

Insert after packlet discovery:

> The cache holds only chunks that can be fetched again, so any cached chunk may be evicted at any time. It is bounded per Space by `cache_max_gib` and has no age limit.
>
> **Eviction.** When the cache exceeds its limit, one background task evicts to `CACHE_LOW_WATER_PERCENT` of it. Unread prefetched chunks older than `PREFETCH_PROTECT_SECONDS` go first, oldest first, then all other chunks in least-recently-used order. A foreground read moves a prefetched chunk into the normal order. Serving a chunk to a peer counts as use.
>
> **Accounting.** Sizes and access order are held in memory with a running total, so hits and inserts neither scan nor commit. Access order is persisted in one transaction at least every `CACHE_RECENCY_PERSIST_SECONDS` while it is changing. When an existing store is opened, cache files without a record are deleted.
>
> **Free space.** The cache keeps the smaller of `DISK_RESERVE_PERCENT` of its volume and `DISK_RESERVE_BYTES_MAX` free, evicting below its own limit when necessary. The reserve is measured on the volume, so it also holds when several Spaces share a disk.
>
> **Failure.** Caching is best effort. A verified chunk is returned to its readers even when it cannot be stored; the failure is logged and counted in `uncached_chunks`.

### `03-sparse-storage-and-s3.md` → Assumptions and open questions (Add)

Append to **Decisions**:

> - *Hedge rather than always race.* **Start a second source only after the first exceeds its own 95th-percentile latency, within a 10 % budget.** Racing every chunk doubles transfer and competes for the same downlink during bulk hydration.
> - *Measured latency instead of relay detection.* **Rank by observed cost and drop the special case for relayed peers.** A slow relay ranks low from its own samples, without `kleyad` exposing path types.
> - *Free-space reserve instead of a host-wide cache budget.* **Keep `cache_max_gib` per Space and let every daemon respect the same volume reserve.** Each Space runs its own daemon, so a shared budget would need coordination between processes.

### `04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Add)

Append:

> `kleya` signs an optional `site` into each `SpaceGrant`. `kleya space mount` uses `--site`, or `hydration.local_site` when the flag is absent. `kleya space attach --node` and `kleya launch --space` use only `--site` and otherwise issue an unlabelled grant, because the operator's own site does not describe the Node. An unlabelled member matches only `*` and its endpoint ID. Peers learn a site only from a verified grant, never from `PeerPresence` hints.

### `04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Add)

Append to the role-tagged stream list:

> - Opening a stream (`BusRequest::OpenStream` through claim) always runs to completion in a daemon-owned task, even when the requester has gone away; an unwanted stream is then dropped. Cancelling midway would leave a `StreamReady` reply queued on the shared session socket for the next caller. Once claimed, a stream can be cancelled at any time by dropping it.

### `05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Add)

> - **Concurrent dispatch.** Each connection serves up to `NFS_INFLIGHT_RPCS_MAX` RPCs concurrently and writes each reply as a whole record when it is ready, so replies may be out of request order and match by XID. At the limit the server stops reading from the socket. Warm reads and metadata calls therefore proceed while cold reads wait.
> - **Per-inode mutation ordering.** `WRITE3`, `SETATTR3` and size-setting `CREATE3` hold an async per-inode lock from the check for local extents through commit. Hydrating a remote file into local extents persists `has_upper_extents` under that lock, and a waiting mutation reloads the inode after acquiring it. Lock order is inode lock, then `meta_lock`; `meta_lock` is never held across an await.
> - **Disk space.** `FSSTAT3` reports the size of the volume holding the local store and counts evictable cache as free. A mutation that runs out of space evicts cached chunks and retries once, then returns `NFS3ERR_NOSPC`.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

Replace the cold-chunk row:

> | Cold chunk `READ3` miss | Retry eligible sources with backoff from 50 ms to 1 s, timed from the first request for the chunk; return `NFS3ERR_JUKEBOX` on failure during the first `5 s`, then `NFS3ERR_IO` at `15 s`. Other RPCs on the connection stay responsive | Next `open()` / `read()` hydrates normally |

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Add `[--site <label>]` to `kleya space mount` and `kleya space attach`, and append:

> Rules are edited in `SpaceConfig` and take effect at the next `mount` or `attach`, which deliver the configuration to the daemon. `kleya space status` lists each hydration source with its site, strategy, hit and failure counts, hedge wins and latency, followed by cache use, limit and evictions; `--json` carries the same data under `hydration`.

### `02-cli-surface.md` → Subcommands (Modify)

In the `kleya launch` synopsis, change the Space group to:

> `[--space SPACE [--ws WS] [--lease-mode strict|optimistic] [--site LABEL]]`

`--site` without `--space` is a usage error.

### `08-testing.md` → Regression coverage (Add)

> - Verify Spaces hydration: a stalled cold read does not delay a warm read on the same connection; concurrent readers of one chunk cause one fetch; a miss from the faster source does not beat a hit from the slower one; a cancelled hedge leaves the peer session usable; concurrent writes to an unhydrated file both survive; `never` produces a logged, counted failure; eviction stops at the low-water mark; read-ahead does not evict recently read chunks; and with a full disk, cold reads succeed and writes return `NFS3ERR_NOSPC`.

---

## Type changes

`SpaceConfig`, `SpaceGrant` and the `status` variant of `SpaceIpcResponse` gain properties; their other properties are unchanged and omitted here.

```json
{
  "$comment": "Fragment for 2026-12-23-spaces_hydration. Folds into spaces canonical-types.schema.json on merge.",
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "SiteLabel": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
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
      "$comment": "Add this optional property.",
      "properties": { "hydration": { "$ref": "#/$defs/HydrationPolicy" } }
    },
    "SpaceGrant": {
      "$comment": "Add this optional property; omit it from the signed CBOR body when unset.",
      "properties": { "site": { "$ref": "#/$defs/SiteLabel" } }
    },
    "SpaceIpcResponse": {
      "$comment": "In the status variant only, add this property and require it.",
      "required": ["hydration"],
      "properties": { "hydration": { "$ref": "#/$defs/HydrationStatus" } }
    }
  }
}
```

---

## Implementation notes

Deliver in this order. Each step is independently testable and useful without the later ones.

1. **Close the write race.** `materialize_remote_if_needed` (`crates/space-nfs/src/vfs.rs:1052`) writes the remote content into local extents outside `meta_lock` and sets `has_upper_extents` only on the caller's copy. Two concurrent first writes can let one mutation's hydration overwrite the other's data. Add the per-inode lock before enabling concurrent dispatch; it affects `write`, `setattr` and `create` in the same file. [Durable Spaces edits](2026-12-23-spaces_durability.md) needs this lock too and should land straight after this step, before the rest of this list.
2. **Concurrent dispatch.** Rework `serve_connection` (`crates/space-nfs/src/server.rs:238`) into a reader, bounded handler tasks and a single reply writer. Dropping the connection drops its handlers but not shared flights.
3. **Cache accounting and eviction.** Replace the per-call transactions in `record_lru` and the table scan in `evict_lru_if_needed` (`crates/space-nfs/src/storage.rs:771`) with the in-memory index. Return the fetched bytes when `put_cached_chunk` fails in `hydrate_chunk` (`vfs.rs:912`). Add `NoSpc = 28` to `NfsStat3`, and replace the constants in the `FSSTAT` handler (`server.rs:847`). Do this before parallel fetches, which multiply insert rate.
4. **Flights and parallel chunks.** Put the flight map in `SpaceVfs` around `hydrate_chunk` (`vfs.rs:901`), and fetch the slices of `read_remote_payload` (`vfs.rs:1010`) concurrently in file order. Extend `ChunkHydrator::fetch_chunk` with a foreground or prefetch intent. Replace the fixed 50 ms retry loop.
5. **Packlet discovery.** Split listing out of `PackletIndex::fetch_or_discover` (`crates/space-daemon/src/hydrate.rs:188`) into a shared background run started where `set_s3` is called (`service/attach.rs:498`). It takes over the work of the `discovery` lock and `Known::start_again`, whose tests must keep passing.
6. **Cancellation-safe opens.** `PeerClient::open` (`crates/space-daemon/src/mesh.rs:142`) awaits `open_bi` (`bus.rs:250`) under the session mutex. Run it in a spawned task that owns an `Arc` of the session. Hedging depends on this.
7. **Selection and hedging.** Write ranking, sampling, budget and rule matching as pure logic in a new `space-core` module that takes explicit timestamps, and drive it from `MeshHydrator`. Use `HYDRATION_ATTEMPT_TIMEOUT_MS` for chunks; `FETCH_TIMEOUT` (30 s) stays for snapshots.
8. **Policy, grants and CLI.** Add the types beside `SpaceConfig` (`crates/space-core/src/model/records.rs:197`), include `site` in `SpaceGrantBody` (`crypto/records.rs:285`) for signing and verification, and add `--site` in `clap_args.rs`. `build_attach_grant_request` (`crates/kleya-cli/src/space.rs:1038`) already sends the whole `SpaceConfig`.
9. **Read-ahead and status.** Add these last; read-ahead is only useful once fetches are parallel.

New bounds go in the owning crate's `limits.rs`: those in `01-domain-model.md` in `space-core`. The inline numbers under source selection (failure count and cooldown, exploration ratio, hedge window and allowance, hit-rate floor) also become named constants. Add the new validators to [`.mutants.toml`](../../.mutants.toml), and test every bound at `limit - 1`, `limit` and `limit + 1`.

Measure cold sequential, cold random and warm throughput before step 1 and after steps 3, 4 and 7, so the effect of each is known.

---

## Merge plan

1. Apply each `Proposed changes` block to its canonical page and set that page's `**Date:**` to the merge date.
2. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), merging the three partial entries into the existing definitions.
3. Confirm the user documentation and packaged skill listed above match the shipped flags and fields.
4. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
5. Move the entry in [`.specs/README.md`](../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- NFSv3 clients on macOS and Linux send multiple outstanding RPCs on one connection and accept replies in any order.
- Opening a stream through local `kleyad` is cheap relative to a WAN round trip, so serialized opens per peer do not limit throughput.

**Decisions**

- *Adaptive by default.* **Rules override measurement; they do not replace it.** Fixed bandwidth figures go stale when a laptop changes networks.
- *Rules name both ends.* **Match on (reader, source).** One `SpaceConfig` is copied unchanged to every member, so a source-only rule would impose the operator's view of the network on each Node.
- *Signed site labels.* **Carry `site` in `SpaceGrant`.** Endpoint IDs change when a cloud Node is replaced, and self-declared labels would let a member choose how others treat it.
- *No separate default strategy.* **Unmatched sources are `adaptive`; a final `*` rule changes that.** Avoids two ways to express the same thing.
- *No `race` strategy.* **`prefer` with hedging covers the latency case.** Adding `race` waits for measurements that show a need.
- *`never` is a reader preference, not access control.* **It stops this reader using a source; it does not stop a peer serving others.** Access remains governed by `SpaceGrant`.
- *One chunk per peer request.* **Keep single-digest `FETCH_CHUNKS` requests for hydration.** Batches would tie the fate of many chunks to one stream and complicate hedging.
- *Clean break.* **Add fields without version negotiation.** Kleya is pre-release. Unlabelled grants keep their current encoding, but older builds reject labelled grants and configurations with `hydration`, so all members upgrade together.

**Open questions**

- The numeric limits are starting values. Should acceptance require a benchmark across LAN, same-region S3 and relayed-peer profiles before they are fixed?
- The first write to a remote file still hydrates the whole file, now in parallel. Should extent-level copy-on-write follow as a separate change spec?

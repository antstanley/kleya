# 04 — Streaming BLAKE3 File Copy

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** nodes

`kleya node copy HANDLE SOURCE DEST [--force] [--resume]` transfers one regular file per operation between the controller and `kleya-noded` using role `7` (`FETCH`) or role `8` (`STORE`) streams bridged via `kleyad`, verified end-to-end with `BLAKE3`.

---

## Transfer, atomic placement and resume rules

- **Path and source checks:** `kleya-noded` opens paths as the development user (relative to standalone command `cwd`, expanding leading `~` / `~/` to home, following symlinks as a command would) and refuses non-regular sources without blocking. Known refusals (existing destination without `--force`, missing/unwritable directory) return before any data stream opens.
- **Streaming and compression:** Both ends stream `256 KiB` pieces with at most four queued (bounded memory, no upper file-size limit) wrapped in one zstd frame unless `KLEYA_NO_COMPRESSION=1`. Lengths, offsets, and `BLAKE3` digests always measure uncompressed bytes; a truncated zstd frame fails the transfer.
- **Atomic placement:** Receivers stage into `.kleya-copy-<6-random>` in the destination directory, verify byte count and whole-file `BLAKE3` digest against `Sent(Sum)`, apply permission bits masked to `0777` (no ownership or timestamp mutation), `fsync` the file, rename to the final name, and `fsync` the directory. On mismatch, disconnect, or cancel, remove the temporary file. If SIGINT ends an upload after the last byte was sent, the file can be in place on the Node all the same. Forced copies replace destination symlinks atomically; directory destinations receive the source basename.
- **Failure on the Node:** If the Node gives up during a transfer, for example because its disk is full, `kleya` stops the transfer and reports the reason of the Node (see [Refusal while `kleya` waits for something else](03-process-io-and-terminals.md#pipe-and-pty-rules)).
- **Resumable downloads (`--resume`):** Downloads stage in `DEST.kleya-part` under an exclusive lock verified for owner UID and inode identity before connecting. `kleya` hashes the partial file before it connects, in pieces after each of which SIGINT ends it, and sends `(size, blake3)` in `Fetch.resume`. `kleya-noded` continues from that offset only if its leading bytes match the prefix digest, restarting from 0 otherwise; final verification always checks the whole file. Uploads do not resume.

---

## Assumptions and open questions

**Assumptions**

- Destination filesystems support atomic same-directory `rename` and POSIX advisory file locks (`flock`).

**Decisions**

- *Retain dedicated role 7/8 streaming over `kleyad-streams.sock`.* **Keep single-file copy in `kleya-noded` independent of `kleya-spaced`.** Allows operators to copy files to or from Nodes that do not enable Spaces.

**Open questions**

- (None at this stage.)

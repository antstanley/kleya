# 08 — Testing

**Status:** Draft · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Scope:** Repo-wide

[Workspace CI](../.github/workflows/ci.yml) runs `cargo llvm-cov nextest` across all workspace crates. Default suites use local fixtures and loopback daemons; the [manual AWS procedure](../docs/e2e-aws.md) is separate from automated CI.

## Responsibilities

Use the smallest test that observes the relevant effect. Distinguish pure domain behavior, capability-bus IPC and wire protocols, operating-system behavior (loopback NFSv3 mounts, PTYs, permissions), and cloud emulator results.

## Tiers

| Tier | Subject | Evidence boundary |
|---|---|---|
| Unit | Type constructors, limits, config parsing, crypto, chunking, slice routing, framing | Local invariants and failure branches |
| Component loopback E2E | `kleya-net` router, `node-daemon` (`loopback_e2e`), `space-daemon` (`daemon_e2e`), `space-nfs` (`nfs_protocol`, `nfs_access`, `nfs_dispatch`, `nfs_disk`, `mutation_ordering`, `kernel_mount`, `kernel_replies`, `linux_mount_vcs`), `space-s3` (mock HTTP S3), `kleya-cli` (`unified_cli`, `space_access`) | Real `kleyad` + `kleya-noded` + `kleya-spaced` + `kleya` over `AF_UNIX` + loopback `iroh` + loopback `NFSv3` |
| CLI & plugin fixtures | [CLI tests](../crates/kleya-cli/tests/) (`cli_smoke`, `config_roundtrip`, `help`, `build_revision`, `release_names`, `unified_cli`) and [`kleya-node-aws/tests/stdio_binary.rs`](../crates/kleya-node-aws/tests/stdio_binary.rs) | Argument parsing, four-format config round-trip, fake `node-provider/v1` RPC, and stream isolation |
| AWS emulator | [`crates/kleya-node-aws/tests/floci_node_lifecycle.rs`](../crates/kleya-node-aws/tests/floci_node_lifecycle.rs) | Ignored EC2/SSM/IAM/KMS Node lifecycle, encrypted root EBS, and zero-ingress SG cases |
| Live AWS | [Manual checks](../docs/e2e-aws.md) | Operator-controlled resource lifecycle |

## Per-crate test conventions

- `kleya-cli/tests/`: `cli_smoke.rs`, `config_roundtrip.rs`, `help.rs`, `build_revision.rs`, `release_names.rs` (which reads the manifest named by `KLEYA_DIST_MANIFEST`, and requires it when `CI` is set), `node_revoke.rs` (every outcome of `kleya node revoke` against a scripted and a real local `kleyad`), and `unified_cli.rs` (including full `kleya` → controller `kleyad` → QUIC `kleya/core/1` + `kleya/node/1` → node `kleyad` → `kleya-noded` loopback E2E).
- `kleya-net` and `kleya-daemon`: post-quantum `kleya/core/1` enrollment, held-dial fairness, ALPN and `route_key` multiplexing, `kleyad-streams.sock` claim-token bridging, handshake channel binding, revision admission, peer roles, revocation, and authenticated `kleyad` update, probation and rollback.
- `node-daemon`: loopback `kleya/node/1` execution, op-ID replay ring, readiness probes, `.config/` rollback, zstd pipes, PTY resize/cancel, and resumable BLAKE3 file copy.
- `space-core`, `space-s3`, `space-nfs`, `space-daemon`: hybrid `mldsa65-ed25519` + `ML-KEM-768` + `BLAKE3` crypto, FastCDC + `.spack` `Range` hydration, S3 `412` fencing/quarantine, pure-Rust `NFSv3`/`MOUNTv3` + Linux `mount -t nfs` `git worktree`/`jj workspace`, owner-only access and teardown through the kernel clients of Linux and macOS, `route_key` multi-Space isolation, `CapabilityControl` enrollment, and `kleyad` restart survival.

### Floci

The separate `floci` job in [ci.yml](../.github/workflows/ci.yml) starts Floci and runs `cargo nextest run -p kleya-node-aws --run-ignored all` against `localhost:4566`. The job is marked `continue-on-error: true` to keep emulator checks advisory.

## Regression coverage

- Exercise bindings and duplicate keys in all four formats (TOML, YAML, JSON, JSONC). Session provider fixtures isolate local tools and check mixed issuance, wrong identities, malformed or expired grants, profile isolation, Git approvals, and composite `mldsa65-ed25519` `kleya-session-v2` issuer signatures. Windows CI invokes [test.ps1](../tools/windows-session/test.ps1) through WSL.
- Exercise post-quantum `kleya/core/1` pairing (`ML-KEM-768`, `ML-DSA-65`, `BLAKE3-XOF`) across automatic `secret` enrollment, composite `BLAKE3` `fingerprint` enrollment, interrupted-commit recovery, and parked-session reuse.
- Exercise peer roles with real `kleya/core/1` connections: a Node this host controls is refused by this host's own `paired-controller-only` capability, this host's controller is admitted, and a peer with both roles loses access when its `controller` session ends.
- Exercise revocation against a Node that is offline, replies with an error, or never replies. In each case the controller's record is `revoked`, no session of any kind stays open, the Node is refused again after `kleyad` restarts, and a handshake that overlaps the revocation is not admitted.
- Release client tests inspect the loopback TLS `ClientHello` to confirm TLS 1.3-only `supported_versions` and an `X25519MLKEM768` key share, and verify `blake3.sum` digest checks with zero SHA-256 fallback.
- Compare the [release binary table](cli/specs/02-capability-lifecycle.md#release-binaries) with `dist manifest`, and run `kleya update` against a loopback release that uses the package archive names: every installed binary is replaced, and a release that lacks one is refused with every file unchanged.
- Exercise `kleya-noded` end-to-end over a real loopback `kleyad` capability bus (`kleyad.sock` + `kleyad-streams.sock`), verifying `paired-controller-only` enforcement, 4,096-entry op-ID replay rejection, stream-arrival start semantics, zstd pipe flushing, PTY resize/cleanup, a `Resize` that arrives in two parts around the end of its process, and resumable BLAKE3 file copy. Interrupt the read of a frame at each of its bytes, and check that the next read returns the whole frame.
- Exercise `node-provider/v1` stdio JSON-RPC dispatch against a deterministic fake plugin binary (covering `DescribeProvider`, `Launch`, `WaitRunning`, `List`, `Describe`, `Terminate`, `FindByNonce`, `EnrollmentPreflight`, `EnrollmentSeal`, SIGINT `Cancel`, oversized-frame rejection, and untrusted-permission plugin refusal) plus Floci integration tests inside `kleya-node-aws` (verifying encrypted root EBS mappings and zero-ingress security group).
- Exercise `enroll-provider/v1` (`kleya-enroll-aws`) with mock IMDSv2/KMS fixtures confirming zero cloud SDKs in `kleyad` and rejection of mismatched instance IDs or KMS key IDs.
- Verify failure-domain isolation: killing or restarting `kleyad` or `kleya-noded` leaves active `kleya-spaced` loopback `NFSv3` mounts operational, and capability daemons re-register automatically with jittered backoff upon `kleyad` restart.
- Exercise `NodeReadinessProbe` across `cloud-init`, `immediate` (bare-metal/macOS/container), and failing custom probe configurations.
- Verify Spaces causal `.spack` → `.snap` → `WorkspaceLease` flushes, HTTP `412` fencing/quarantine (`ROFS` + `ws/.quarantine/`), live `SpaceGrant` expiry + peer `RevokeCredentials` zeroization, reader-role control-frame rejection, and cold S3 `Range GET` packlet discovery.
- Verify that a Space mount serves only its owner: connection-owner lookup, single-use export tokens, the activation gate, refusal of other uids, root and malformed credentials, ownership and mode masking, and `FILE_BYTES_MAX` at each mutating procedure. `kernel_mount` repeats the owner, other-user and root checks through the real kernel clients of Linux and macOS, and records what they send.
- Verify that unmount, daemon stop, forced unmount and grant expiry run the same teardown steps in the same order, close every NFS connection and zeroize `k_local`; that data still in the kernel's cache when a teardown starts reaches the snapshot or the local store; that a busy mountpoint changes nothing; that attaching a held workspace, with or without `--ws`, keeps its unflushed edits; that a workspace is neither visible nor writable before it is loaded, nor after an attach that failed, which also releases the lease; that a release and a fenced flush lose no edit made while they run; that files open in a workspace that was released are stale after the next attach; that the kernel finds a file right after the attach although a program looked for it before; and that an accept error does not end the server.
- Verify Spaces durability: edits survive `SIGKILL`, `unmount --offline`, a forced unmount with a failing flush, and a stop while suspended; a resumed workspace continues when its lease is its own and is quarantined when it was taken; edits made during a flush or a fence are not lost; a crash at every step of a flush, a rename, a fence, an adoption, a re-attach, and the creation or deletion of a store leaves a store that resumes and an intact quarantine; a store of another Space, another version or another key is left as it is; the content of a file that was moved out of the snapshots can be read after the bucket has deleted it, wherever the file is and however its workspace was given up; a daemon without a grant says that it has a store and nothing of what is in it; `repo/` survives a clean unmount and remount on the same host; and `kleya terminate` treats a Node whose daemon crashed or restarted with unflushed edits as unconfirmed. The crash tests kill a real process with `SIGKILL` at each numbered step until a run passes the last one.
- Verify the order of changes to a remote file in a Space: concurrent writes to an unhydrated file both survive; a file removed or published, or a workspace fenced, during the hydration for a write is not changed; a guarded `SETATTR3` compares the `ctime` again after it has waited; a `CREATE3` whose hydration fails changes nothing, and one whose name comes to stand for another file acts on that file; what a failed change left beyond the end of a file never shows; a change that is cancelled while it waits, also by a shutdown, changes nothing; and no inode lock outlives its last user.
- Verify that a Space serves the calls of one connection concurrently: a stalled cold read does not delay a warm read; warm reads proceed while `NFS_COLD_RPCS_MAX` cold reads wait, and one more is put off and changes nothing; a client that leaves gives up what waits. `kernel_replies` has a script delay, reorder, hold and put off replies to the real kernel clients of Linux and macOS and prints what it measures. Its ignored tests do the same with full counts.
- Verify the chunk cache: eviction starts above the limit, stops at the low-water mark and leaves the free-space reserve; unread prefetched chunks go first once they are no longer protected; a reopened store has the persisted order and no stray file. With a full disk, on a small volume that the test mounts, cold reads succeed, writes return `NFS3ERR_NOSPC`, files can be removed, a store opens, and an operation that fails loses nothing.
- Verify that `kleya terminate` keeps the Node when a Space on it does not confirm its unmount and the answer is no, late, interrupted or impossible to give, and that only `--discard-unflushed` skips that question.
- Verify that stored Space records are judged by the store's time: a lease written under a grant that has since expired stays readable, and a record stored after expiry is refused whatever timestamp it carries, on attach, flush, `verify-commit` and `gc`. Check that a refused record, whatever its timestamp, can be replaced, and that a commit signed offline verifies after its attestation is uploaded in time. Check that a refused or unanswered write counts as done or as refused only if the store shows which, that `revoke`, `rotate-keys` and `recover --lost-record` otherwise say that the result is not known, and that a daemon goes on from every lease it has stored itself. Check the skew, copy-window and lease-mark limits at `limit - 1`, `limit` and `limit + 1`, refusal of multipart objects, and that a refused record stops `gc` with nothing deleted.
- Verify that a writer grant limited to one workspace cannot authorise a `SliceRoot` or a shared-slice `SnapshotHeader`.
- Verify that a host refuses a lease older than its mark after a restart, both one of a lower epoch and an earlier flush of the same epoch. Check that the command in its message, run as printed on a machine without a mark, ends with a lease that the host accepts, and that `kleya space recover` restores access after a copied bucket and after a lost lease.
- Interleave a Space flush with every object-store request of a garbage collection, and check after each run that the committed snapshot and all its chunks are readable. Cover reused chunks, late and unacknowledged commits, fenced hosts, the retention boundary, and each condition that must stop a collection before it deletes anything.
- Verify that `kleya space recover` finds a lease whose snapshot or any chunk is missing, restores the marked snapshot or the next complete one, names a newer complete snapshot in the question whenever it does not choose it, names every lost file when none is complete, and changes nothing after a store error, a refusal or a second run. Run a collection between the question and the repair, and check that no lease ever names a snapshot that is gone and is reported as repaired.
- Verify that a revocation ends a member's authority at `revoked_at` on attach, flush, `verify-commit`, `gc` and the peer handshake, that records stored earlier stay valid, and that a later grant for the same host works. An open session with the revoked member ends on `kleyad` too, although neither side sends anything. Stop the command at every store request and check that either the old or the new access record is in force and that repeating it, on the same machine or another, finishes.
- Verify that `kleya node revoke` completes and prints the Node's own revocation before it asks about Spaces, against scripted and real `kleyad`s and with the question on a pseudo-terminal. Only `y` or `yes` entered after the question, or `--spaces`, ends the Node's access; a declined, late or interrupted question, and a command without a terminal, change no access record. The keys of a Space that does not list the Node never change. A locked key store, a silent worker, a store that fails and a member that cannot get keys each leave the other Spaces to be revoked, never hold the command past its limits, and never end in `0` after a yes; a change that is cut off says whether nothing was stored, that is not known, or only steps are left; a Space that the Node enters while the question waits is not changed, and one that it leaves is; a Space whose access record is lost counts as not checked, and lists the Node again only if it is attached after the record was replaced; `74` and `76` of the Node's own revocation stay visible.
- Verify that no access record is published while the operator's copy is behind the store or a live member would be left without keys, and that the command never exits `0` when a live member that the store shows has no delivery, with hosts attaching and other operators publishing at every step. An attach that is refused because the daemon ends leaves no presence.
- Verify that what a member stored under a grant that lists every revocation of it still counts after any conflict between access records has ended, and that nothing it stored after a revocation that its grant does not list does.
- Verify that a host that was offline during several rotations collects the current keys and reads every generation, that a revoked member's keys open nothing written after the rotation, that a flush across a rotation commits under the new keys, and that an older, missing or conflicting access record never replaces a newer one.
- Verify the loss of every copy of the access record in the same orders of events, with and without objects of the lost generations and with a host that returns with its copy. After `kleya space recover --lost-record`, every generation that sealed something can be read, no grant given before counts on any host, including one that was offline and one that no object names, and objects that name other generations add none and hide none. What a host stored counts without a word of the owner only if the keys of the only lost record show that the host had access until the end, and nothing that is stored after the search began counts. Stop the command at every store request and repeat it.
- Verify the access record over every order of events within small bounds, with two operator machines, two members and the revoked one, commands that overlap, stop and lose replies, and someone else who puts back older records and deletes or damages objects. In every state: no host or machine accepts a record that lacks a revocation it has seen; no operator that has seen a revocation delivers keys to the revoked member; a grant that a revocation ended never counts again; exit `0` implies a delivery for every live member that the store shows; and no lease that passes is released from a holder who was not revoked. From every state, repeating the documented commands ends in one record that all hosts and machines have, with every revocation that a machine or remaining host had seen.
- Run random histories of flushes, takeovers, crashes, broken connections, releases, collections and repairs, in which a flush and a collection can stop between any two requests, and check after every step that the committed snapshot is complete. The default run takes a few seconds; `KLEYA_TEST_ORDERS=<first>..<end>` runs other seeds of the same test. Run every short history of flushes, losses and collections, and check that following the printed `--mark` always ends with a lease that every host accepts.
- The `space-s3` loopback tests judge records by the `Date` and `Last-Modified` that an HTTP server sends. `crates/space-s3/tests/store_contract.rs` holds the same checks for a real store. They are `#[ignore]` and take a scratch bucket from `KLEYA_S3_CONTRACT_BUCKET`, with optional `KLEYA_S3_CONTRACT_REGION`, `KLEYA_S3_CONTRACT_ENDPOINT` and `KLEYA_S3_CONTRACT_RENAME_HEADER`.
- Exercise `CoreFrame::InstallCore` over a real paired loopback session: an accepted push, its reply, the restart signal and confirmation by the next process. Check that the restart follows when the controller closes the connection at once, disconnects before the reply, or never closes. For each refusal (size, digest, revision, short or long body, binary that does not run) check that the reason reaches the controller, that the executable is unchanged and that no `kleyad.pending` or staged file remains.
- End the session while `kleyad` restarts the unit of a pushed capability, and check that a unit that does not register is still rolled back. Check that another capability or `kleyad` is refused until then, and that nothing is installed after a new `kleyad` is in place.
- For a pushed capability, fail the restart, the restart of the rollback or both, with a unit that then runs, does not run or does not answer. Check that the previous binary is in place and that the answer tells the state of the unit first. A previous binary that starts and ends at once must not be reported as rolled back.
- Enable and update `spaces` on a Node whose `kleyad` may change no unit. Both must succeed once `kleya-spaced` is in place, and fail without it.
- Compare the sudo rule of a launched Node with the command that `kleyad` runs, at the length limits of both names, and with a list of commands it must refuse. On a disposable Linux host with systemd and passwordless `sudo`, an `#[ignore]` test in `crates/kleya-daemon/tests/restart_rule.rs` installs the rule with the lines of the bootstrap script for an account without other rights. It asks sudo about the same commands and runs `kleyad`'s unit control as that account, with the rule and without it. It removes what it added.
- Check that a Node closes a `kleya/core/1` connection that opens with anything but `CoreFrame::Challenge`, and that a handshake passed between two QUIC connections is refused on both ends with neither binding changed.
- Verify the receive limits of an unauthenticated peer at 65,535, 65,536 and 65,537 bytes, that it cannot open a second bidirectional stream or any unidirectional stream, and that each limit is raised after authentication on `kleya/core/1`, `kleya/node/1` and `kleya/space/1`.
- Verify each queue of unauthenticated connections at one below its maximum, at it and one above, that a quiet source survives a flood from another, that entries expire without new arrivals, that a session that ends unauthenticated leaves no relay behind while the capability keeps its socket open, and that a source is ignored after 1,024 failed dials in 60 seconds and no other source is.
- Verify that repeated `accept` errors on a bus, stream or capability control socket delay clients but never end a daemon, and that a capability that stops reading its notifications is unregistered.
- Verify that text from a fake provider plugin, a fake `kleyad`, a fake Node control stream and a fake `kleya-spaced` cannot put a control or bidirectional character on `kleya`'s stdout or stderr, in text and JSON, for results, prompts and logs. The same tests check that non-English text is unchanged, that `--json` parses back to the original strings, and that process streams are not altered, in a pipe and on a terminal.
- Verify that `kleya` rejects invalid received frames with status 74, and test the `REMOTE_REASON_CHARS_MAX` bound at 199, 200 and 201 characters. Close stdout or stderr before a result, a question and a hint, and check that only the hint is given up. Verify that a launch, a Node update and an unacknowledged revocation do the same without a reader as with one.
- Verify the bytes of `connect`, `node exec`, `node harness`, `node apply` and `space exec` over real daemons where they exist, on a pipe, a terminal and a shared file, and that lost output of a process that succeeded gives status 74.

## Snapshot tests (`insta`)

Bootstrap rendering snapshots in `crates/kleya-node-aws/` cover AL2023 Node bootstrap across Ghostty, enrollment mode, and capability combinations. Review changes with `cargo insta review`; never regenerate blindly. The largest script, with every option and both architectures, must leave at least 4 KiB of the 16 KiB limit.

---

## Coverage

`cargo llvm-cov nextest --workspace --fail-under-lines 50` runs in CI. The 50 % line floor is a guardrail, not a target — contributors add focused unit and integration tests for every change.

---

## CI matrix

[ci.yml](../.github/workflows/ci.yml) has `test`, `macos` and `floci`, [skill-package.yml](../.github/workflows/skill-package.yml) has `skill-package`, and [windows-session.yml](../.github/workflows/windows-session.yml) has `windows-session`. Documentation-only changes skip Rust CI.

| Job | Steps | Blocking? |
|---|---|---|
| `test` | `cargo metadata --locked`, `fmt --check`, `clippy --workspace --all-targets --all-features -- -D warnings`, `dist manifest`, `llvm-cov nextest --workspace --fail-under-lines 50` (which reads that manifest, with `/tmp` in memory), `deny check` | Yes |
| `macos` | On `macos-26` for a pull request, and on `macos-15`, `macos-26` and `xcode-27` (macOS 27) for a push to `main`, arm64: `nextest` for `space-nfs`, `space-daemon` and the `terminate` tests of `kleya-cli`, which mount with Apple's NFS client and ask on a pseudo-terminal. Nothing is skipped there. On Linux, tests that mount skip themselves without `sudo`, `mount.nfs`, `jj` or `python3`, but fail if `CI` is set | Yes |
| `floci` | Wait for Floci health, run `cargo nextest run -p kleya-node-aws --run-ignored all` against `localhost:4566` | **No** (`continue-on-error: true`) |
| `windows-session` | Exercise the signed bridge via WSL and publish its archive | Yes |
| `skill-package` | Package the `using-kleya` skill, verify the `.skill` archive, smoke-test `install-skill.sh` against a fake `$HOME`, check release-installer provenance | Yes |

Workflow files reference version tags pinned in [actions.lock](../.github/workflows/actions.lock).

---

## Local checks

[Development guidelines](development-guidelines.md#definition-of-done) list hook and CI commands. [CONTRIBUTING](../CONTRIBUTING.md) covers isolated test and emulator setup.

## Assumptions and open questions

**Assumptions**

- Emulator runs need Docker and an available Floci endpoint.

**Decisions**

- *Separation.* **Keep emulator results separate in an advisory CI job.** Partial emulator API coverage limits the conclusions a green emulator build supports on its own.
- *Loopback multi-daemon E2E tests.* **Exercise real `kleyad`, `kleya-noded`, `kleya-spaced`, and `kleya` binaries/routers in-process over `AF_UNIX` and loopback `iroh`.** Catches framing, routing, and lifecycle bugs without cloud credentials.

**Open questions**

- What emulator evidence would justify making the Floci job blocking?

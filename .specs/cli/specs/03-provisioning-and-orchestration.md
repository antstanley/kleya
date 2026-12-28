# 03 — Pluggable Provider Provisioning and Cross-Capability Orchestration

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** cli

`kleya` orchestrates compute provisioning through out-of-process `node-provider/v1` plugins, Core host enrollment through `kleyad`, and cross-capability Space attachment through `kleya-spaced` in one transactional UX without coupling Spaces to compute providers.

---

## Cross-capability workflows

- **Single-pass Node + Space launch (`kleya launch [--provider <p>] --space <space> --ws <ws> [--shared-write] [--connect]`):**
  1. Resolves `<p>` from `--provider`, `KLEYA_PROVIDER`, or `Config.default_provider`, validates local inputs (the Library, `SpaceConfig`, `RemoteMachine`, `RemoteJob`, terminal requirement for `--connect`), unlocks `KeyEnvelope` once in `kleya` memory, and spawns trusted `kleya-node-<p>` (`node-provider/v1`) for the duration of the launch.
  2. Calls `DescribeProvider`, `EnrollmentPreflight` and `Launch` + `WaitRunning` on `kleya-node-<p>`, and refuses a [backend](../../nodes/specs/05-compute-provider-plugins.md#backends) that cannot mount a Space before `Launch`, passing `enabled_capabilities = ["nodes", "spaces"]` and `[providers.<p>]` config; on `--enrollment secret`, `kleya` passes `EnrollmentSeal` responses to `kleyad` to complete `kleya/core/1` post-quantum enrollment.
  3. Ensures `kleya-noded` and `kleya-spaced` are installed and enabled on the Node via `CoreFrame::InstallCapability` / `EnableCapability`.
  4. Has the Node start the daemon of the Space (`CoreFrame::EnableCapability` with its name). Queries the remote `kleya-spaced`'s `(IrohEndpointId, HybridSigningPublicKey, mlkem768_encaps_key)` over `kleyad`'s paired `kleya/core/1` session (`CoreFrame::CapabilityControl` carrying `SpaceIpcRequest::EnrollInfo`), mints a bounded `SpaceGrant` + `ML-KEM-768`-encapsulated subkey bundle, delivers it via `CoreFrame::CapabilityControl` carrying `SpaceIpcRequest::AttachGrant` to mount `~/space/<space>` and attach `ws/<ws>`, and zeroizes root keys in `kleya` memory.
  5. Applies `RemoteMachine`, attaches the [Library](../../06-launch-and-connect.md#library-of-a-launch), runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly. The shell or harness is an ordinary `kleya/node/1` run of `kleya space exec --ws <ws> --no-watch <space> -- <program>` on the Node, with `kleya` from the `PATH` of programs, so it has the credentials and author of the Space. `kleya node harness --space` does the same. Neither `kleya-noded` nor its protocol knows about Spaces. `RemoteJob` runs outside of the workspace. Both get the secrets of [`--preset`](../../11-credentials-and-sso.md#secrets-for-programs).
- **Attaching a Space to an existing Node (`kleya space attach <space> --node <handle> --ws <ws> [--shared-write]`):** Performs steps 3–4 directly over the paired `kleya/core/1` session via `kleyad.sock` — zero compute provider plugin invocation when `<handle>` matches a paired `HostBinding`.
- **Graceful Space lease release on termination (`kleya terminate <handle>`):** Before invoking `kleya-node-<p>` `Terminate`, unmounts each Space on the Node over `kleyad`, names what was never published there, asks about any Space that does not confirm it (see [Terminate](../../06-launch-and-connect.md#terminate)), and only then invokes `Terminate` on `kleya-node-<p>`, removes `HostBinding` upon authoritative termination confirmation, or without `Terminate` if the machine is [gone](../../06-launch-and-connect.md#a-machine-that-is-gone), and records provider-confirmed termination so another host can safely take over any remaining lease.
- **Non-cloud Nodes (`bare-metal`, `macos`, `container`):** `kleya node enroll <name> --endpoint <endpoint-id> --fingerprint <hex>` creates and pairs a `HostBinding` directly via `kleyad` without spawning any `kleya-node-<p>` plugin.

---

## Assumptions and open questions

**Assumptions**

- Additional compute providers (`kleya-node-hetzner`, `kleya-node-gcp`, `kleya-node-docker`, third-party plugins) implement `node-core`'s `node-provider/v1` stdio JSON-RPC protocol without modifying `kleya`, `kleyad`, `kleya-noded`, or `kleya-spaced`.

**Decisions**

- *Out-of-process `node-provider/v1` child per invocation.* **Spawn `kleya-node-<p>` once for the lifetime of a cloud provisioning command and exchange typed JSON-RPC messages over stdin/stdout.** Keeps all cloud compute SDKs out of `kleya`, adds negligible (~2–5 ms) overhead against cloud API calls, and maps SIGINT cleanly to a `cancel` RPC before EOF teardown.
- *Native bus orchestration over cross-CLI shelling.* **Drive remote Node enrollment, capability push, and Space attachment through `kleyad.sock` typed RPCs.** Eliminates brittle stdout parsing, secret-bearing shell pipelines, and duplicate provider lookups.

**Open questions**

- (None at this stage.)

# 12 — Remote service

**Status:** Deprecated · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** Repo-wide

This monolithic single-binary service specification is superseded by [`core/README.md`](core/README.md) (`kleyad` networking, post-quantum `kleya/core/1` enrollment, ALPN capability bus, and updates) and [`nodes/README.md`](nodes/README.md) (`kleya-noded` machine settings, jobs, process I/O, terminals, file copy, and `node-provider/v1` compute plugins). Retained for historical reference only.

---

## Historical summary

Prior to the modular capability refactor (`2026-12-21`), `kleya-cli` bundled both the remote execution daemon (`kleya service`) and the local `iroh` broker (`kleya daemon`) on ALPN `kleya/remote/2`. That architecture was split into:

1. **`kleyad` ([`core/README.md`](core/README.md)):** Minimal zero-SDK Core daemon owning the single `iroh` 1.7 `Endpoint`, durable `Ed25519` + `ML-DSA-65` host identity, `kleya/core/1` post-quantum enrollment (`ML-KEM-768` + `BLAKE3-XOF`), held-dial fairness, ALPN + `route_key` routing, and the `v1` `0600` Unix-socket capability bus (`kleyad.sock` + `kleyad-streams.sock`).
2. **`kleya-noded` ([`nodes/README.md`](nodes/README.md)):** Pluggable Nodes execution daemon on ALPN `kleya/node/1` owning `NodeReadinessProbe`, `RemoteMachine`, `RemoteJob`, `TerminalAdapter`, pipe/PTY process I/O, and streaming BLAKE3 file copy.
3. **`kleya-enroll-aws` ([`core/specs/01-identity-and-enrollment.md`](core/specs/01-identity-and-enrollment.md)):** Out-of-process one-shot `enroll-provider/v1` helper keeping AWS IMDSv2/KMS SDKs out of `kleyad`.

### Updating the service

Remote `kleyad` updates (`CoreFrame::InstallCore`) with probation rollback and `CoreFrame::InstallCapability` capability binary updates now live in [`core/specs/04-supervision-and-updates.md`](core/specs/04-supervision-and-updates.md) and [`cli/specs/02-capability-lifecycle.md`](cli/specs/02-capability-lifecycle.md).

---

## Assumptions and open questions

**Assumptions**

- Historical readers needing pre-refactor `kleya/remote/2` protocol details can inspect git history prior to `2026-12-21`.

**Decisions**

- *Deprecate in place rather than delete.* **Retain `12-remote-service.md` as a deprecated pointer.** Preserves stable inbound links from earlier merged change specs.

**Open questions**

- (None at this stage.)

# Kleya Core (`kleyad`) specifications

**Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding and testing discipline in [`../development-guidelines.md`](../development-guidelines.md), and shared types in [`../canonical-types.schema.json`](../canonical-types.schema.json) apply across `kleyad`.

| Page | Topic |
|---|---|
| [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, zero-cloud-SDK crate shape, and scope summary |
| [`specs/01-identity-and-enrollment.md`](specs/01-identity-and-enrollment.md) | Durable `Ed25519` + `ML-DSA-65` host identity, `kleya/core/1` post-quantum enrollment, `enroll-provider/v1` workload helper, reconnects, and revocation |
| [`specs/02-transport-and-alpn-router.md`](specs/02-transport-and-alpn-router.md) | Single `iroh` 1.7 `Endpoint`, per-ALPN QUIC connection isolation, opaque `route_key` multiplexing, held-dial DoS fairness, and `N:N` peer dialing |
| [`specs/03-capability-bus-ipc.md`](specs/03-capability-bus-ipc.md) | Owner-only `0600` Unix-socket capability bus (`v1`), registration, auth policies, `CoreFrame::CapabilityControl`, and safe-Rust `UnixStream` bridging |
| [`specs/04-supervision-and-updates.md`](specs/04-supervision-and-updates.md) | Capability binary installation, `blake3.sum` verification, independent systemd units, supervision without systemd, and `kleyad` probation rollback |
| [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for `kleyad` state, `kleya/core/1` frames, `enroll-provider/v1` helper frames, and capability bus IPC `v1` |

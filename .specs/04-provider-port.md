# 04 — Provider Port

**Status:** Deprecated · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The in-process `CloudCompute` and `KeyStore` traits and monolithic `kleya-aws` adapter are superseded by the out-of-process `node-provider/v1` stdio JSON-RPC plugin contract and reference `kleya-node-aws` binary in [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md). Legacy SSH keypair and launch-template ports are removed. Retained for historical reference only.

---

## Historical summary

Prior to the modular capability and provider refactor (`2026-12-21`), `kleya-core` defined in-process `CloudCompute` and `KeyStore` traits implemented by `crates/kleya-aws` (`AwsEc2`) and `crates/kleya-cli/src/key_store_fs.rs` (`FsKeyStore`). That design was retired when:

1. AWS EC2/SSM/IAM/KMS compute provisioning moved to the standalone `kleya-node-aws` (`node-provider/v1`) binary;
2. Remote AWS IMDSv2 + KMS workload enrollment decryption moved to the standalone `kleya-enroll-aws` (`enroll-provider/v1`) binary;
3. Operator AWS SSO + STS session verification moved to `kleya-auth-aws`; and
4. Legacy SSH keypair management, EC2 launch templates, and TCP-22 attachment were removed in the Nodes clean break.

See [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md) and [`core/specs/01-identity-and-enrollment.md`](core/specs/01-identity-and-enrollment.md) for the active contracts.

---

## Assumptions and open questions

**Assumptions**

- Historical readers needing exact pre-refactor `CloudCompute` or `KeyStore` definitions can inspect git history prior to `2026-12-21`.

**Decisions**

- *Deprecate in place rather than delete.* **Retain `04-provider-port.md` as a deprecated pointer.** Preserves stable inbound links from earlier change specs and design history.

**Open questions**

- (None at this stage.)

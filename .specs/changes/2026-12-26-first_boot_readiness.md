# Change: Recognise the end of the first boot

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes

The `cloud-init` readiness probe of `kleya-noded` will read the status record that `cloud-init` keeps in `/var/lib/cloud/data/status.json`, and will no longer run `cloud-init status`. That command fails for every user except `root` during the first boot of Amazon Linux 2023, so a new Node never reports that it is ready.

---

## Motivation

`kleya launch --wait-bootstrap` on Amazon Linux 2023 pairs with the Node and then gets `Ready { ready: false }` until its 900-second budget ends with exit `8`. `kleya-noded` runs as `ec2-user`. On the first boot `/run/cloud-init` has mode `0700`, so `cloud-init status` ends with a `PermissionError` and exit 1, and the probe takes that as "not ready". After a reboot the directory has mode `0755` and the same Node is ready at once. This was seen on two arm64 Nodes with `cloud-init` 22.2.2; every command that opens a `kleya/node/1` session depends on the probe, so `kleya connect` and `kleya node exec` are refused too.

The record itself is not closed. `cloud-init` writes it to `/var/lib/cloud/data/status.json` with mode `0644`, in a directory with mode `0755`; `/run/cloud-init/status.json`, which the command reads, is a symbolic link to it.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`.specs/nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Define the `cloud-init` probe by the status record; add one assumption and two decisions |

`NodeReadinessProbe`, `NodeFrame` and `NodeDaemonConfig` keep their shape, so no schema changes.

---

## Proposed changes

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

>   - `cloud-init`: verifies `cloud-init status` completed successfully and confirms no OpenSSH listener or unmasked SSH activation unit exists (default on `aws-ec2` Nodes).

Becomes:

>   - `cloud-init`: verifies in `/var/lib/cloud/data/status.json` that `cloud-init` has ended without errors, and confirms no OpenSSH listener or unmasked SSH activation unit exists (default on `aws-ec2` Nodes).

### `.specs/nodes/specs/01-protocol-and-readiness.md` → The `cloud-init` record (Add)

A new subsection after the list of probes:

> ### The `cloud-init` record
>
> `kleya-noded` reads at most `CLOUD_INIT_STATUS_BYTES_MAX` (64 KiB) of the record. `cloud-init` has ended without errors when all of these hold for the object `v1`:
>
> | Field | Condition |
> |---|---|
> | `stage` | Present and `null`: no stage is running |
> | `modules-final.finished` | A number: the last stage has ended |
> | `start` and `finished` of every stage | No stage has a `start` without a `finished` |
> | `errors` of every stage | Empty or absent |
>
> A record that is missing, larger than the limit, not JSON or without `v1` means "not ready". `recoverable_errors`, which newer versions add to each stage, are warnings and do not count. Times are only tested for being numbers, because their meaning differs between versions (seconds since 1970, or since boot).
>
> The record always belongs to the current boot. `cloud-init` deletes it in its first stage, before the network is up, and `kleyad.service` starts after `cloud-final.service`, with `kleya-noded.service` after `kleyad.service`. If an administrator disables `cloud-init` after the first boot, the record of its last run stays and the Node remains ready.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Assumptions (Add)

> - `cloud-init` keeps its data in the default `/var/lib/cloud`. Its record has had the fields above, mode `0644` and atomic replacement in the versions checked: 22.2.2 (Amazon Linux 2023), 23.4, 24.4, 25.3 and the development branch of December 2026.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Decisions (Add)

> - *Source of the `cloud-init` result.* **The record in `/var/lib/cloud/data`, not `cloud-init status` or `systemctl show cloud-final.service`.** The command needs `/run/cloud-init`, which is closed to `ec2-user` on the first boot of Amazon Linux 2023. The state of the unit is readable but covers the last stage only, and gives no error text.
> - *Recoverable errors.* **Do not block readiness.** `cloud-init` uses them for warnings such as a deprecated setting. A bootstrap script that fails is an entry in `errors`.

---

## Implementation notes

Commit `fix(nodes): recognise the end of the first boot on Amazon Linux 2023` on this branch already has most of the code, in `crates/node-daemon/src/readiness.rs`. These differences remain:

1. **An absent `errors` list counts as empty.** `parse_cloud_init_done` treats any object in `v1` without an `errors` array as failed. `cloud-init` itself reads the field with an empty default. An added object in a later version would otherwise bring back the fault that this change removes. An `errors` value that is present and not an empty array still means "not ready".
2. **Test the newer record.** Add a case with times as seconds since boot, `recoverable_errors` in each stage (one of them not empty) and no `modules-init`: ready. Add a case for an object without `errors`: ready, and one for `errors` that is not an array: not ready.
3. **Comment on `CLOUD_INIT_STATUS_FILE`.** Say why the record belongs to the current boot: the deletion by the first stage and the order of the units.
4. **Snapshot of the unit order.** Add an assertion beside the bootstrap tests in `crates/kleya-node-aws/src/bootstrap.rs` that `kleyad.service` has `After=… cloud-final.service` and `kleya-noded.service` has `After=… kleyad.service`, because the probe now depends on it.
5. **`docs/e2e-aws.md` → Manual live smoke procedure.** After the `kleya launch --wait-bootstrap` step, add that the command must return `0` on the first boot, without a reboot, and that this is checked on Amazon Linux 2023 before each release. No automated test covers the file modes of a real first boot.

The edits to `docs/nodes.md` and `docs/troubleshooting.md` in that commit stay: they ship with the code. Its edit of the canonical page is undone here and comes back with the merge. `skills/using-kleya` needs no change.

**Acceptance.** `kleya launch --wait-bootstrap` with a `kleya-noded` of this branch returns `0` on a new Amazon Linux 2023 Node that has never been rebooted, and `kleya node exec <node> -- true` returns `0` after it and again after one reboot.

---

## Merge plan

1. Apply the blocks above to `.specs/nodes/specs/01-protocol-and-readiness.md` and set its `**Date:**` to the merge date. There are no type changes and no new pages.
2. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD`.
3. Move this file to `.specs/changes/merged/` and add one `../` to its relative link.
4. In `.specs/README.md`, move the entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- The SSH part of the probe works for `ec2-user` on the first boot. It is known to pass after a reboot; the acceptance launch confirms it for the first boot.

**Decisions**

- *Keep `/run/cloud-init` as it is.* **The bootstrap script does not change its mode.** Opening the directory would undo a restriction of the image, and `cloud-init` keeps instance data in it.
- *No fallback to the command.* **One source.** The record is the file that the command reads, so the fallback could only succeed where the record already does.
- *Naming the failed check.* **Not part of this change.** The reply stays a yes or no here; a separate change makes `kleya-noded` say what it waits for.

**Open questions**

- *Mode of `/run/cloud-init`.* Why is it `0700` on the first boot only? The unit files of upstream 22.2.2 do not explain it. This blocks nothing, because the design does not use the directory.

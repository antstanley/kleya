# Change: Recognise the end of the first boot

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes

The `cloud-init` readiness probe of `kleya-noded` will read the status record that `cloud-init` keeps in `/var/lib/cloud/data/status.json`, and will no longer run `cloud-init status`. On Amazon Linux 2023 that command fails for every user except `root` once the bootstrap has installed its packages, so a new Node never reports that it is ready.

---

## Motivation

`kleya launch --wait-bootstrap` on Amazon Linux 2023 pairs with the Node and then gets `Ready { ready: false }` until its 900-second budget ends with exit `8`. `kleya-noded` runs as `ec2-user`. After the bootstrap `/run/cloud-init` has mode `0700`, so `cloud-init status` ends with a `PermissionError` and exit 1, and the probe takes that as "not ready". After a reboot the directory has mode `0755` and the same Node is ready at once. This was seen on two arm64 Nodes with `cloud-init` 22.2.2. Every command that opens a `kleya/node/1` session depends on the probe, so `kleya connect` and `kleya node exec` are refused too.

The mode comes from the image, not from the first boot. Its `cloud-init` package has the line `d /run/cloud-init 0700 root root` in `/usr/lib/tmpfiles.d/cloud-init.conf`. Each stage of `cloud-init` sets the directory to `0755`, but `systemd` applies all such lines again when a package that brings a `tmpfiles.d` file is installed. The bootstrap installs one (`subversion`, in the group "Development Tools") during the last stage. The same can happen on a Node that has long been ready, whenever its user installs such a package.

The record itself is not closed. `cloud-init` writes it to `/var/lib/cloud/data/status.json` with mode `0644`, in a directory with mode `0755`; `/run/cloud-init/status.json`, which the command reads, is a symbolic link to it.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`.specs/nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Define the `cloud-init` probe by the status record; add one assumption and three decisions |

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
> `kleya-noded` reads the record anew for each `Check`, and at most `CLOUD_INIT_STATUS_BYTES_MAX` (64 KiB) of it. In the object `v1`, each member that is itself an object is a stage. `cloud-init` has ended without errors when all of these hold:
>
> | Field of `v1` | Condition |
> |---|---|
> | `stage` | Present and `null`: no stage is running |
> | `modules-final.finished` | A number: the last stage has ended |
> | `start` and `finished` of every stage | If `start` is a number, `finished` is one too |
> | `errors` of every stage | Absent, or an empty array |
>
> A record that is missing, unreadable, larger than the limit, not JSON or without the object `v1` means "not ready". So does an `errors` value of another type. `recoverable_errors`, which newer versions add to each stage, does not count. Times are only tested for being numbers, because their meaning differs between versions (seconds since 1970, or since boot).
>
> The record can come from an earlier boot. `cloud-init` deletes it in its stage `init-local`, but on EC2 Amazon Linux 2023 replaces that stage with a command that leaves the record, and every later stage overwrites only its own entry. Between two stages of a reboot the record therefore looks finished. `kleya-noded` does not read it then: on `aws-ec2` Nodes `kleyad.service` starts after `cloud-final.service`, and `kleya-noded.service` after `kleyad.service`. A host that sets `cloud-init` with units of its own must keep this order. If `cloud-init` does not run in a later boot, for example because an administrator has disabled it, the record of its last run stays and the Node remains ready.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Assumptions (Add)

> - `cloud-init` keeps its data in the default `/var/lib/cloud`. It writes its record with the fields above, with mode `0644` and by atomic replacement, in the versions checked: 22.2.2 (Amazon Linux 2023), 23.4, 24.4, 25.3 and the development branch of December 2026.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Decisions (Add)

> - *Source of the `cloud-init` result.* **The record in `/var/lib/cloud/data`, not `cloud-init status` or `systemctl show cloud-final.service`.** The command needs `/run/cloud-init`, which Amazon Linux 2023 closes to `ec2-user` whenever a package with a `tmpfiles.d` file is installed. The state of the unit is readable but covers the last stage only, and gives no error text.
> - *Recoverable errors.* **Do not block readiness.** They are the messages that `cloud-init` logged as a warning or worse in a stage that it completed, down to the notice of a deprecated setting. A bootstrap script that fails is an entry in `errors`.
> - *Record of an earlier boot.* **Counts.** The bootstrap script runs once, on the first boot, and a reboot does not repeat it. A reboot does clear its error: the last stage runs again without the script and overwrites its entry. No Node becomes ready by that, because the script stops at the first error of its install section and installs the units of the daemons at the end of it. A Node has no SSH, so refusing an old record would lock its owner out when `cloud-init` is disabled or cannot start.

---

## Implementation notes

The code is on the branch of this change spec.

1. **Probe.** `crates/node-daemon/src/readiness/cloud_init.rs` reads and judges the record; `check_cloud_init_and_ssh` in `crates/node-daemon/src/readiness.rs` calls it in place of the command. A comment on the path says why the order of the units matters.
2. **Limit.** `CLOUD_INIT_STATUS_BYTES_MAX` is in `crates/kleya-core/src/limits.rs`.
3. **Tests of the record**, beside the code. Ready: the record of a first boot of Amazon Linux 2023; a newer record with times as seconds since boot, `recoverable_errors` in each stage (one of them not empty) and no `modules-init`; an object without `errors`. Not ready: each condition of the table broken on its own; `errors` that is not an array; a record that is missing, cut off or cannot be read; one byte more than the limit. The limit and one byte less are ready.
4. **Mutation tests.** `.mutants.toml` lists `cloud_init.rs`, as for every parser.
5. **Order of the units.** A test in `crates/kleya-node-aws/src/bootstrap.rs` asserts that `kleyad.service` has `cloud-final.service` in `After=`, and `kleya-noded.service` has `kleyad.service`. The snapshots show both lines, but do not say that the probe needs them.
6. **User docs.** `docs/nodes.md` and `docs/troubleshooting.md` describe the condition instead of the command. `docs/nodes.md` also names the unit order that `--readiness cloud-init` needs on a host with units of its own: `cloud-init status` noticed a running reboot by itself, because `/run/cloud-init/result.json` is missing until the last stage has ended, and the record does not. In `docs/e2e-aws.md`, the manual live smoke procedure says that `kleya launch --wait-bootstrap` must return `0` without a reboot, and that this is checked on Amazon Linux 2023 before each release: no automated test covers the file modes of a real first boot. `skills/using-kleya` needs no change.

**Acceptance.** `kleya launch --wait-bootstrap` with a `kleya-noded` of this branch returns `0` on a new Amazon Linux 2023 Node that has never been rebooted, and `kleya node exec <node> -- true` returns `0` after it and again after one reboot.

---

## Merge plan

1. Apply the blocks above to `.specs/nodes/specs/01-protocol-and-readiness.md` and set its `**Date:**` to the merge date. There are no type changes and no new pages.
2. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD`.
3. Move this file to `.specs/changes/merged/` and add one `../` to its relative link.
4. In `.specs/README.md`, move the entry from Proposed to Merged, and write `- (None at this stage.)` under Proposed if nothing else is there.

---

## Assumptions and open questions

**Assumptions**

- The SSH part of the probe works for `ec2-user` on the first boot. It is known to pass after a reboot, and it only asks `systemctl show` and `ss`, which need no rights; the acceptance launch confirms it for the first boot.
- `systemd` closed `/run/cloud-init` in the way that Motivation describes. This follows from the package scripts and the install times on one of the two Nodes; nobody watched the mode change. The design does not depend on it.

**Decisions**

- *Keep `/run/cloud-init` as it is.* **The bootstrap script does not change its mode.** Opening the directory would undo a restriction of the image, and the next installed package could close it again.
- *No fallback to the command.* **One source.** The record is the file that the command reads, so the fallback could only succeed where the record already does.
- *Naming the failed check.* **Not part of this change.** The reply stays a yes or no here; a separate change makes `kleya-noded` say what it waits for.

**Open questions**

- (None at this stage.)

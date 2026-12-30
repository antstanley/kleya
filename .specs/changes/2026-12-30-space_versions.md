# Change: Notice hosts of a Space with an older Kleya, and keep them from harming the others

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** Kleya maintainers · **Target:** spaces, cli, with additions to the development guidelines

A Space will record which format its shared data has. A host whose Kleya is older than that format will stop publishing and applying shared data, keep its own work, and say which command updates it. `kleya space members` will show the version of every host. If `kleya` and the `kleya-spaced` of a Space do not understand each other because one is older, the error will name both builds and what to do, and no longer an internal message.

---

## Motivation

The hosts of a Space write to the same records, and nothing checks that they agree on what these mean. Since v0.1.0-rc.8, several changes came with the sentence "Update all hosts of a Space" in the changelog, because an older host can undo what a newer one does: it can delete refs that another host still needs, or publish the work of a third host as its own. Who overlooks the sentence finds out through lost refs. A host with full access also [repairs a shared root](../spaces/specs/01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) that it cannot read, and so could replace a newer root as if it were damaged.

On one host, `kleya update` leaves mounted Spaces running with the earlier `kleya-spaced`, on purpose. A request that this one does not know fails with `invalid SpaceIpcRequest JSON: unknown variant …`, and one that it answers in an earlier form with `kleya-spaced sent an invalid SpaceIpcResponse`. Neither says that the two are of different builds. For a Node, `kleyad` and `kleya-noded` are compared and named already. This change does the same for Spaces.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | `SpaceFormat`; two fields of `PeerPresence`; the constant; when a root is repaired |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | What an outdated host does with the shared slices |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | `format.sealed` in the layout; when it is read and written |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | The state `outdated`; `members`; an answer that is not understood |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya status` reports an outdated Space |
| [`07-error-model.md`](../07-error-model.md) | `RevisionMismatch` for `kleya-spaced` |
| [`development-guidelines.md`](../development-guidelines.md) | When the format is raised |
| [`08-testing.md`](../08-testing.md) | The tests |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/spaces.md`](../../docs/spaces.md) (a section "Update the hosts of a Space"), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`members`, `status`), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (both messages), [`docs/getting-started.md`](../../docs/getting-started.md#6-update-kleya) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `SPACE_FORMAT` | `2` | Format of the data that hosts of a Space write for each other. A Space without a `SpaceFormat` record has format 1 |

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`SpaceFormat`** — signed record decrypted from `format.sealed`, carrying `space_id`, `format` (`u32 >= 2`), `updated_at`, `author_endpoint`, `signer_public_key`, optional `grant` and `signature`. It says which format the shared slices have. Only a host with an unlimited writer grant, or the root key, may write it. Its fields never change, in no format, because a host of any later or earlier version has to read it.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

In the entry on `PeerPresence`. Current text:

> `mlkem768_encaps_key_b64` (the daemon's key for receiving new ones), `updated_at`, and member `signature`.

Becomes:

> `mlkem768_encaps_key_b64` (the daemon's key for receiving new ones), optional `revision` and `format` (the build of its `kleya-spaced` and the `SPACE_FORMAT` of that), `updated_at`, and member `signature`. A presence without the last two is of a host from before format 2. They are for display, and no host decides anything by them.

### `.specs/spaces/specs/01-domain-model.md` → Lifecycle: workspace lease and partition fencing (Add)

After the paragraph on roots that are repaired:

> A host repairs a root only if the [format](../spaces/specs/03-sparse-storage-and-s3.md#format-of-the-shared-data) of the Space is not higher than its own. What an outdated host cannot read is newer and not damaged.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Shared slices (Add)

At the end of the section:

> **An outdated host.** If the Space has a higher format than the `kleya-spaced` of a host, that host publishes and applies nothing in the shared slices, and neither shows nor takes over contributions. Refs, artifacts and `shared/` stay there as they were last applied. Its workspaces go on: files are flushed, leases are renewed, and its commits travel as a contribution with each workspace, which a newer host can read. It takes no workspace that another host held last, because what that host stored may be of the new format. Once its Kleya is updated, it goes on as after a break: what it changed meanwhile is compared with the bases and published or kept beside the stored values.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Current text:

> ├── access-held/

Becomes:

> ├── format.sealed                            # SealedEnvelope<SpaceFormat> (If-None-Match "*", then If-Match)
> ├── access-held/

`format.sealed` also joins the names that make a prefix count as in use, and `SPACE_LAYOUT_NAMES`.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Format of the shared data (Add)

A new section after "Shared slice publication":

> ### Format of the shared data
>
> `format.sealed` holds the highest format in which anybody has published shared data. Without it, the format is 1.
>
> - **Reading.** Each pass over the shared slices reads the two roots first and then this record, with `If-None-Match`, so an unchanged record costs one small request. If its `format` is higher than `SPACE_FORMAT`, the pass ends there and the host is outdated. The same request is made before a workspace is attached that another host held last.
> - **Writing.** Before a host with an unlimited grant writes the first root in a Space whose format is lower than its own, it writes the record, with `If-Match` or `If-None-Match: "*"`, and waits for the confirmation. On `412` it reads the record again. Nobody lowers it.
> - **No gap between the two.** A newer host writes the record before the root. An older one that has read the root before the newer host replaced it fails with `412` at its own `If-Match`, and one that has read it afterwards finds the new format. Operation heads are written after the roots of the same pass, so they follow the same check. A head that an outdated host was writing at that moment is one more head, which `jj` merges.
> - **Authority.** The record follows the rules in [Authority of stored records](../spaces/specs/03-sparse-storage-and-s3.md#authority-of-stored-records), for a writer that is not limited to workspaces. A limited host therefore cannot stop the others with it. One that does not verify is reported and counts as if it were not there.
> - **Taking it back.** Every host keeps the highest format that it has verified in its local store and goes on with that if the record is missing or lower. A host with an unlimited grant and that format writes the record again.
>
> A host with a local copy, one without a mount and `kleya-spaced worker` follow the same rules. `gc` and `recover` need the format too: an outdated one deletes and repairs nothing and exits `2` with the message below, because it cannot tell what newer data refers to.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on the states of the shared data:

> `outdated` means that the Space has a newer format than this `kleya-spaced`. Shared data is then neither published nor applied here, and `last_error` says why and what helps:
>
> ```text
> another host uses a newer Kleya, whose shared branches and files this one could damage (format 3, this host has 2). Your edits and commits here are kept. Update Kleya here, then run: kleya space unmount work, and mount it again
> ```
>
> On a Node, the last sentence names `kleya cap update spaces --node <node>` and the command that attaches the Space again. `outdated` wins over every other state of the shared data. `ws flush` and `ws release` treat it like `failing`: they store the workspace and name what is left. `ws attach` of a workspace that another host held last exits `2` with the same message.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **A `kleya-spaced` of another build.** Updating `kleya` does not end a mounted Space, so a daemon may be older than the `kleya` that asks it. Most requests work all the same, and nothing is compared before them. If the daemon answers `invalid`, or its answer cannot be read, `kleya` looks up its revision with `ListCapabilities`, for at most `REVISION_ASKED_SECONDS` (2). If that is another one than its own, the command fails with `RevisionMismatch` (74):
>
> ```text
> kleya-spaced of space 'work' is of build 33804d0e7f58 and this kleya is 1191c52c2da1, and they do not understand each other in this. The Space stays mounted and nothing was changed. To give it the new one: kleya space unmount work, then kleya space mount work
> ```
>
> - On a Node it names `kleya cap update spaces --node <node>` and the command that attaches the Space again. If `kleya` has the older build, it says to update `kleya` instead. It can tell that only if both are releases, and otherwise names both ways.
> - The reason of an `invalid` answer follows in parentheses, unless it is that of a request that the daemon could not decode. A refusal for another reason, such as a wrong name, may have nothing to do with the build, and nobody should have to guess.
> - If both are of the same build, or the revision cannot be found out, the message and the exit code are those of the answer.
>
> A `kleya-spaced` that cannot decode a request answers `invalid` with `this kleya-spaced does not know the request`, and writes the error of the decoder to its log.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Revoking access and rotating keys (Modify)

Current text:

> expiry and whether it has the current keys.

Becomes:

> expiry, whether it has the current keys, and the build and format of its `kleya-spaced`. If the format is lower than that of the Space or of another host, the line ends with `outdated`. A host from before format 2 shows `build=- format=1`.

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify)

Current text:

> | `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused |

Becomes:

> | `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused, or the shared data of a Space is `outdated` |

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> `RevisionMismatch` (74) also stands for a `kleya-spaced` that answers a request with `invalid`, or in a form that `kleya` cannot read, and is of another build. A `kleya` or `kleya-spaced` that is outdated for a Space returns `ConfigInvalid` (2) where it refuses a command for that, because an update helps and a repetition does not.

### `.specs/development-guidelines.md` → Definition of done (Add)

> **Data that hosts share.** A change to what one host of a Space stores for another, that is records, snapshots, names of refs, or files under `repo/.git/` that Kleya manages, answers one question in its pull request: what does a host without this change do with it? If that host could lose, hide, damage or wrongly publish something, the change raises `SPACE_FORMAT` by one and lists it in the table beside the constant. If it only sees less, the format stays. All raises between two releases can share one number.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the format of a Space with two real daemons, one of which was built with a higher `SPACE_FORMAT` through a test option: the older one publishes and applies nothing, repairs no root, keeps its edits and contributes its commits, and goes on after an update.
> - A test holds a digest of the field names of every stored record. It fails when one changes, and its message names the rule on `SPACE_FORMAT`.

---

## Type changes

[`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) gets `SpaceFormat`:

```json
{
  "$defs": {
    "SpaceFormat": {
      "description": "format.sealed. These fields never change.",
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "format", "updated_at", "author_endpoint", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "format": { "type": "integer", "minimum": 2, "maximum": 4294967295 },
        "updated_at": { "type": "integer", "minimum": 0 },
        "author_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }] },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    }
  }
}
```

- `PeerPresence` gets the optional properties `revision` (a string of 1 to 64 printable ASCII characters without spaces) and `format` (an integer, at least 1).
- `SpaceMember` gets the required properties `revision` (the same string, or `null`), `format` (an integer, at least 1) and `outdated` (a boolean).
- The `state` of the shared data in `DurabilityStatus` gets the value `outdated`.

---

## Implementation notes

### What was looked at

- **Records refuse fields that they do not know.** `PeerPresence`, `SliceRoot` and `SnapshotHeader` in [`records.rs`](../../crates/space-core/src/model/records.rs) have `deny_unknown_fields`, and the signature covers a body with all fields. An older host can therefore neither read nor verify a record with a new field, and cannot even learn that it is newer. That is why the format has a record of its own whose shape stays.
- **An older host repairs what it cannot read.** A host with an unlimited grant, a mark and the data replaces a refused root by itself. Without the rule above, the first new field in a root would start that.
- **The revision is there already.** `kleya-spaced` registers with `kleyad` under `DAEMON_REVISION` in [`limits.rs`](../../crates/space-daemon/src/limits.rs), and `ListCapabilities` returns it, also for a Node.
- **Where requests fail.** `ask_space` and `read_next_frame_from` in [`bus.rs`](../../crates/kleya-cli/src/bus.rs) for an answer that cannot be read, `map_space_ipc_error` in [`space.rs`](../../crates/kleya-cli/src/space.rs) for `invalid`, and `handle_connection` in [`ipc.rs`](../../crates/space-daemon/src/ipc.rs) for a request that cannot be decoded.

### Pull requests

1. **Errors that name both builds.** Only `kleya` and one message of `kleya-spaced`. Useful at once, also with daemons that run already, because their text for an unknown request begins with `invalid SpaceIpcRequest JSON:`.
2. **`format.sealed`, `outdated` and `SPACE_FORMAT` 2.** The record, the check in each pass, before a repair, before `gc` and `recover`, and before a workspace is taken from another host. The test on field names and the rule for reviews.
3. **`revision` and `format` in the presence**, `members`, and `kleya status`.

- Format 2 stands for everything that was merged before pull request 2 since v0.1.0-rc.9. Pull request 2 should be in the same release as [the work of other hosts at `refs/space/`](2026-12-27-jj_first_class.md), so that hosts are updated together once and not twice.
- The canonical CBOR of a presence leaves out the two new fields if they are absent, so that signatures of older hosts still verify.
- A host of an earlier version ignores a presence with the new fields. It then does not dial that host and reads from the bucket. An earlier `kleya` shows such a member as `unreadable` and refuses to change the keys, so the machine with the root key is updated first. The changelog says both.
- `SPACE_FORMAT` is in `limits.rs` of `space-core`, with a table in its comment: the number, the change that raised it, and what an older host would do.

### Tests

- `format` one below, equal to and one above `SPACE_FORMAT`; no record; a record that is damaged, signed by a limited member, rolled back, or deleted after a host has seen it.
- Two daemons that publish at the same time, one of them newer, with a pause after each request of the older one: in no order does the older one replace a root of the newer one.
- An outdated host with a root that it cannot read repairs nothing, and `gc` and `recover` change nothing.
- An outdated host: edits are flushed, commits arrive at a newer host as a contribution, `ws release` works, `ws attach` of a workspace of another host exits `2`, and unmount keeps what is not published. After a start with the current format, its branches are published and a diverged one is kept beside the stored one.
- A fake `kleya-spaced` of another build that answers `invalid` to a request that it does not know, `invalid` for another reason, and in a form that cannot be read; the same with the same build, with no `kleyad`, and with a `kleyad` that does not answer. The same for a Node.
- `members` with a presence with and without the new fields, and the key exchange with each.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Fold the Type changes into the schema of the spaces.
3. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **[Make `jj` safe and complete in a Space](2026-12-27-jj_first_class.md)** changes which refs a host shares. Format 2 covers it.
- **[See the state of all Nodes at once](2026-12-26-node_health.md)** owns `kleya status`. The problem `revision` is there already.

---

## Assumptions and open questions

**Assumptions**

- Hosts from before format 2 do not read the record, so nothing keeps them back. The changelog of the release asks once more to update all hosts together. From then on it does not have to be read for this.
- An older host can go on storing its own workspaces. A change for which that is not true would need a stricter rule.

**Decisions**

- *A number for the format, not the build.* **`SPACE_FORMAT` changes only if an older host could do harm.** Builds differ all the time during development, and refusing those would stop every Space at each update.
- *A record of its own.* **Not a field in the roots.** An older host cannot read a root with fields that it does not know, and a field that nobody has verified could be used by a limited Node to stop all others.
- *The data decides, not who is present.* **No host is held back because a newer one is there.** A newer host that only reads changes nothing, and one that has left has still written the new format.
- *An outdated host does not apply shared data either.* **It keeps what it had.** Data of a later format can mean something else, and nobody can test an old program with later changes.
- *No translation and no older format on request.* **Hosts are updated.** Kleya has no release yet that must be supported for long, and two formats at once would double the tests of every shared record.
- *The format is never lowered.* **A Space that was used with a newer Kleya stays with it.** Going back would need a translation too.
- *No comparison before each request.* **Only after a failure.** Most requests work between neighbouring builds, and a mounted Space must stay usable after `kleya update`.

**Open questions**

- *Should `kleya node update` also bring `kleya` and `kleya-spaced` of a Node to the new build?* It updates `kleyad` and `kleya-noded` only, and from a Mac the binaries for a Linux Node have to be named by hand. **Recommendation:** yes, in a change of its own. Until then the messages here name the commands that exist.

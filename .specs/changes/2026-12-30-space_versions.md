# Change: Notice hosts of a Space with an older Kleya, and keep them from harming the others

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** Kleya maintainers · **Target:** spaces, cli, with additions to the development guidelines

A Space will record which format its shared data has. A host whose Kleya is older than that format will stop publishing and applying shared data, keep its own work, and say which command updates it. The machine with the root key raises the format when it gives a newer host access, so the older hosts notice before the newer one has stored anything. `kleya space members` will show the version of every host. If `kleya` and the `kleya-spaced` of a Space do not understand each other because one is older, the error will name both builds and what to do, and no longer an internal message.

---

## Motivation

The hosts of a Space write to the same records, and nothing checks that they agree on what these mean. Since v0.1.0-rc.8, several changes came with the sentence "Update all hosts of a Space" in the changelog, because an older host can undo what a newer one does: it can delete refs that another host still needs, or publish the work of a third host as its own. Who overlooks the sentence finds out through lost refs. A host with full access also [repairs a shared root](../spaces/specs/01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) that it cannot read, and so could replace a newer root as if it were damaged.

On one host, `kleya update` leaves mounted Spaces running with the earlier `kleya-spaced`, on purpose. A request that this one does not know fails with `invalid SpaceIpcRequest JSON: unknown variant …`, and one that it answers in an earlier form with `kleya-spaced sent an invalid SpaceIpcResponse`. Neither says that the two are of different builds. For a Node, `kleyad` and `kleya-noded` are compared and named already. This change does the same for Spaces.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | `SpaceFormat`; two fields of `PeerPresence`; two constants; when a root is repaired |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | What an outdated host does with the shared slices, contributions, claims and workspaces |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | `format.signed` in the layout; when it is read and written; that it is not judged by its storage time |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | `kleya` raises the format before it signs a grant |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | The state `outdated`; `members`; an answer that is not understood; worker commands of an outdated `kleya` |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya status` reports an outdated Space, once |
| [`07-error-model.md`](../07-error-model.md) | `RevisionMismatch` for `kleya-spaced` |
| [`development-guidelines.md`](../development-guidelines.md) | When the format is raised |
| [`08-testing.md`](../08-testing.md) | The tests |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/spaces.md`](../../docs/spaces.md) (a section "Update the hosts of a Space"), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`members`, `status`), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (all messages below), [`docs/getting-started.md`](../../docs/getting-started.md#6-update-kleya) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `SPACE_FORMAT` | `2` | Newest format of the data that hosts of a Space store for each other which this build knows. A Space without a `SpaceFormat` record has format 1 |
> | `REVISION_ASKED_SECONDS` | `2` | Limit on asking `kleyad` for the build of a `kleya-spaced` after a failed request (`kleya-cli`) |

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`SpaceFormat`** — root-signed record at `format.signed`, carrying `space_id`, `format` (`u32 >= 2`) and `signature`, with the record tag `space-format`. It says up to which format hosts may store data in the Space. Its fields never change, in no format, because a host of any later or earlier version has to read it.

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

> **An outdated host.** If the Space has a higher [format](../spaces/specs/03-sparse-storage-and-s3.md#format-of-the-shared-data) than the `kleya-spaced` of a host, that host takes nothing from the others any more and gives them only what is its own:
>
> - It publishes and applies nothing in the shared slices, and stores and deletes no operation heads. Refs, artifacts and `shared/` stay there as they were last applied. Edits of files in `shared/` wait on the host.
> - In `shared/`, whatever [the store decides](../spaces/specs/02-namespace-and-vcs.md#coordination-in-shared) fails with `NFS3ERR_ROFS`, as on a host with a limited grant, and so does a new claim. A claim that the host holds can still be changed and released.
> - It goes on to show the contributions that it has shown, takes no newer ones, takes none over, and restores no quarantine of another host.
> - It attaches no workspace that exists and that it does not hold, because what is stored there may be of the new format.
> - The workspaces that it holds go on: files are flushed, leases are renewed, and its commits travel as a contribution with each workspace, which a newer host can read. A workspace that a newer host takes over meanwhile is fenced, and its edits go to quarantine as usual.
>
> Once its Kleya is updated, it goes on as after a break: what it changed meanwhile is compared with the bases and published or kept beside the stored values.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Current text:

> ├── access-held/

Becomes:

> ├── format.signed                            # SpaceFormat, signed but not sealed (If-None-Match "*", then If-Match)
> ├── access-held/

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

In "Empty prefix". Current text:

> `manifest.sealed`, `access.signed`, or anything under

Becomes:

> `manifest.sealed`, `access.signed`, `format.signed`, or anything under

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

Current text:

> Four objects are not judged by storage time. `SpaceAccess` is signed by the root key and ordered by its `replaces` list.

Becomes:

> Five objects are not judged by storage time. `SpaceAccess` is signed by the root key and ordered by its `replaces` list. `SpaceFormat` is signed by the root key, and the highest number counts.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Format of the shared data (Add)

A new section after "Shared slice publication":

> ### Format of the shared data
>
> `format.signed` holds one `SpaceFormat`: the highest format that a host with access to the Space may store. Without it, that is format 1. It is signed by the root key and, like `access.signed`, not sealed, so that a host can read it whatever keys it has. The number only goes up. A `kleya-spaced` reads the data of every format up to its own `SPACE_FORMAT`. It is **outdated** for a Space with a higher one.
>
> **Raising it.** A `kleya-spaced` can store nothing without a grant, and needs a new one after each start. So `kleya` raises the record before it hands out a grant, and the record is there before the first object of a new format is. `EnrollInfo` has the `format` of the daemon, and one that does not send it is from before format 2.
>
> | Format of the daemon | What `kleya` does before it signs the grant |
> |---|---|
> | Higher than the record, and not higher than that of this `kleya` | Raises the record to it |
> | Not higher than the record | Leaves the record. If the daemon is outdated, the grant is signed all the same, because edits wait there, and stderr says what [`status`](../spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping) says |
> | Higher than that of this `kleya` | Signs no grant and exits `2`: this `kleya` has to be updated first. Otherwise a Node could name any number and stop all other hosts |
> | None, and the Space has a record | Signs no grant and exits `2`, with the command that updates that daemon. It would not notice that it is outdated |
>
> The same is done for `kleya` itself before a worker command that stores signed records, which are `recover` with a repair, `revoke` and `rotate-keys`. The worker reads the record and writes it with `If-Match` or `If-None-Match: "*"`, reads it back as [every other](../spaces/specs/03-sparse-storage-and-s3.md#authority-of-stored-records), and after a `412` begins again. If that fails, the command ends with `Io` (74), and nothing was signed.
>
> **Reading it.** Data first, then the format. Whoever has read what another host has stored reads this record afterwards, and only then uses the data:
>
> - Each pass over the shared slices reads the roots and lists what else it needs, then reads this record, with `If-None-Match`, so an unchanged one costs one small request. After a `412` for a root both are read again. A call in `shared/` that replaces the `coord` root does the same if the root is not the one of the last pass.
> - An attach of a workspace that this host does not hold, a takeover and the restore of a quarantine read it after the lease or the record.
> - Whoever meets a record or snapshot that is missing, cannot be read or does not verify reads it before anything is repaired, replaced or deleted for that reason. This holds for a root, for a claim that would be written over, and for `gc` and `recover`. If the Space has a higher format, the object is newer and not damaged.
>
> A host without a mount and one with a local copy follow the same rules.
>
> **Why that is enough.** The record is stored before the first object of the new format. A host that has read such an object therefore finds the record. One that has read the state before it, and writes afterwards, writes with a condition: its `PUT` of a root fails with `412`, or it was first, and the newer host merges with data of a format that it knows. Operation heads have no condition. One that an outdated host was writing at that moment is one more head, which `jj` merges.
>
> **A record that is lost or put back.** A host keeps its copy at `<state_dir>/<space>/format.signed`, beside that of `access.signed` and by the same rules. If the store has a lower one, none, or one that does not verify, the host goes by its copy and stores that again. A host without a copy takes a record that does not verify for none, and logs a warning.
>
> **Worker commands.** `gc`, `recover`, `revoke` and `rotate-keys` of an outdated `kleya` store and delete nothing and exit `2`, because `kleya` cannot tell what newer data refers to. `recover` without a repair and `members` say on stderr that what they report as unreadable may be newer.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Add)

In the item on the operator workstation, after "wraps the keys of the current generation":

> With the same step it raises the [format of the Space](../spaces/specs/03-sparse-storage-and-s3.md#format-of-the-shared-data) if the daemon has a higher one, or refuses the grant.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on the states of the shared data:

> `outdated` means that the Space has a newer [format](../spaces/specs/03-sparse-storage-and-s3.md#format-of-the-shared-data) than this `kleya-spaced`. Shared data is then neither published nor applied here, and `last_error` says why and what helps:
>
> ```text
> this host is outdated: the Space is used with a newer Kleya, whose shared branches and files this one could damage (format 3, this host has 2). Your edits and commits here are kept. Update Kleya here, then run: kleya space unmount work, and mount it again
> ```
>
> - If shared changes wait, the command in the message is `kleya space unmount work --offline`. A plain `unmount` fails with `FlushIncomplete` as long as they cannot be stored, and names `--offline` too. The local store is then kept with everything in it, and the next mount goes on with it.
> - For a Node, `kleya` puts `kleya cap update spaces --node <node>`, `kleya node exec <node> -- kleya space unmount work` and the command that attaches the Space again in place of the last sentence. `kleya terminate` counts a Space with waiting shared changes as unconfirmed, as before.
> - `outdated` wins over every other state of the shared data. `last_applied` does not move. `ws flush` and `ws release` treat it like `failing`: they store the workspace and name what is left.
> - `ws attach` of a workspace that exists and that this host does not hold, and a `quarantine restore` of another host's, are refused with the same message and exit `2`.
>
> `kleya status` has `outdated` in the line of the Space.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **A `kleya-spaced` of another build.** Updating `kleya` does not end a mounted Space, so a daemon may be older than the `kleya` that asks it. Most requests work all the same, and nothing is compared before them. Two failures can come from the difference: the daemon could not decode the request and answers `invalid` with a reason that begins with `invalid SpaceIpcRequest JSON:`, or `kleya` cannot decode the answer. Only then does `kleya` look up the revision of the daemon with `ListCapabilities`, for at most `REVISION_ASKED_SECONDS`. If it is another one than its own, the command fails with `RevisionMismatch` (74):
>
> ```text
> kleya-spaced of space 'work' is of build 33804d0e7f58 and this kleya is 1191c52c2da1, and they do not understand each other in this. The Space stays mounted. To give it the new one: kleya space unmount work, then kleya space mount work
> ```
>
> - For a Node it names the three commands that a Space there needs, `kleya cap update spaces --node <node>`, `kleya node exec <node> -- kleya space unmount work` and `kleya space attach work --node <node>`, and says to repeat `--ws` or `--shared-write`. A `kleya` on a host that got the Space from its owner, such as a Node, cannot mount it. It gives the same commands for the machine of the owner.
> - If only the answer could not be decoded, the daemon may have done what was asked, such as an unmount. The message says so, in place of `The Space stays mounted.`
> - A command that goes on without the answer names both builds where it says why. That is `attach` for a Node that does not tell what it has, and the notice of `revoke`, `rotate-keys` and `recover --lost-record` to each host. `kleya status` and `kleya terminate` do not look the revision up: the first shows it already, and the second has room for a short reason only.
> - Every other `invalid` answer keeps its text and its exit code, whatever the builds are. So does a command that already knows what to do with an earlier daemon, such as `exec`, `store move` and `mount`: these look at the same reason first. The daemon therefore goes on to send the reason as it is.
> - If both are of the same build, or the revision cannot be found out, the message and the exit code are those of the failure.
> - A build is a commit, so `kleya` cannot see which of the two is older. The user documentation says to update `kleya` if a new mount does not help.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Revoking access and rotating keys (Modify)

Current text:

> expiry and whether it has the current keys.

Becomes:

> expiry, whether it has the current keys, and the build and format of its `kleya-spaced`. If that format is lower than the one of the Space, the line ends with `outdated`. A host from before format 2 shows `build=- format=1`. It does not notice that it is outdated, so update it or [end its access](../spaces/specs/06-ipc-and-daemon.md#revoking-access-and-rotating-keys).

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify)

Current text:

> | `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused |

Becomes:

> | `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused, or the shared data of a Space is `outdated` |

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify)

Current text:

> and its daemon names an error or says that the shared data is `incomplete` |

Becomes:

> and its daemon names an error or says that the shared data is `incomplete`. Not if it is `outdated`, because the host reaches the bucket and applies nothing on purpose |

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> `RevisionMismatch` (74) also stands for a `kleya-spaced` of another build that could not decode a request, or whose answer `kleya` could not decode. A command that is refused because `kleya` or `kleya-spaced` is outdated for a Space returns `ConfigInvalid` (2), because an update helps and a repetition does not.

### `.specs/development-guidelines.md` → Definition of done (Add)

> - **Data that hosts share.** A change to what one host of a Space stores for another, that is records, snapshots, names of refs, or files under `repo/.git/` that Kleya manages, answers one question in its pull request: what does a host without this change do with it? If that host could lose, hide, damage or wrongly publish something, the change raises `SPACE_FORMAT` by one and lists it in the table beside the constant. If it only sees less, the format stays. All raises between two releases can share one number. The new version still reads the data of every earlier format, or the change says how it is converted.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the format of a Space with two real daemons, one of which was built with a higher `SPACE_FORMAT` through a test option: the older one publishes and applies nothing, repairs no root, writes over no claim, keeps its edits and contributes its commits, and goes on after an update.
> - A test holds a digest of the field names of every stored record. It fails when one changes, and its message names the rule on `SPACE_FORMAT`.

---

## Type changes

[`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) gets `SpaceFormat`:

```json
{
  "$defs": {
    "SpaceFormat": {
      "description": "Root-signed format.signed, record tag space-format. These fields never change.",
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "format", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "format": { "type": "integer", "minimum": 2, "maximum": 4294967295 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    }
  }
}
```

- The answer `enroll-info` in `SpaceIpcResponse` gets the optional property `format` (an integer, at least 2). A daemon from before format 2 does not send it.
- `WorkerRequest` gets `raise-format` with `config`, `subkeys` and `record` (a `SpaceFormat`, or `null` to only read). `WorkerResponse` gets `format-state` with `format` (an integer, at least 1), the format of the Space afterwards. A `record` that is not higher than the stored one changes nothing.
- `PeerPresence` gets the optional properties `revision` (a string of 1 to 64 printable ASCII characters without spaces) and `format` (an integer, at least 1).
- `SpaceMember` gets the required properties `revision` (the same string, or `null`), `format` (an integer, at least 1) and `outdated` (a boolean).
- The `state` in `SharedPublicationStatus` gets the value `outdated`.

---

## Implementation notes

### What was looked at

- **Records refuse fields that they do not know.** `PeerPresence`, `SliceRoot` and `SnapshotHeader` in [`records.rs`](../../crates/space-core/src/model/records.rs) have `deny_unknown_fields`, and the signature covers a body with all fields. An older host can therefore neither read nor verify a record with a new field, and cannot even learn that it is newer. That is why the format has a record of its own whose shape stays.
- **An older host repairs what it cannot read.** A host with an unlimited grant, a mark and the data replaces a refused root by itself. Without the rule above, the first new field in a root would start that. `v0.1.0-rc.9` does this too, and no record can stop it. Since that release no stored record has got another field, so its hosts can read all of them, except the presence of pull request 3.
- **Every start needs the root key.** A daemon keeps its keys in memory only, so no newer `kleya-spaced` stores anything before a `kleya` with the root key has signed a grant for it. `kleya` already asks for `EnrollInfo` and reads the access record through the worker before each grant.
- **The revision is there already.** `kleya-spaced` registers with `kleyad` under `DAEMON_REVISION` in [`limits.rs`](../../crates/space-daemon/src/limits.rs), and `ListCapabilities` returns it, also for a Node.
- **Where requests fail.** `ask_space` and `read_next_frame_from` in [`bus.rs`](../../crates/kleya-cli/src/bus.rs) for an answer that cannot be read, `map_space_ipc_error` in [`space.rs`](../../crates/kleya-cli/src/space.rs) for `invalid`, and `handle_connection` in [`ipc.rs`](../../crates/space-daemon/src/ipc.rs), which writes `invalid SpaceIpcRequest JSON:`, as rc.9 does. `exec.rs`, `place.rs`, `store.rs`, `host_files.rs` and `quarantine.rs` in `kleya-cli` look for that text, and `exec.rs` for the name of the field in it, to go on with an earlier daemon.

### Pull requests

1. **Errors that name both builds.** Only `kleya`. Useful at once, also with daemons that run already.
2. **`format.signed`, `outdated` and `SPACE_FORMAT` 2.** The record, `raise-format` and the four cases before a grant, the check wherever data of others is used, and both rows of `kleya status`. The test on field names and the rule for reviews.
3. **`revision` and `format` in the presence**, and `members`. In the same release as pull request 2, because an older `kleya` cannot read the new presence, and format 2 stands for both.

- Format 2 stands for everything that was merged before pull request 2 since v0.1.0-rc.9, such as [the work of other hosts at `refs/space/`](2026-12-27-jj_first_class.md), which is on `main`. Pull request 2 should be in the first release that has it, so that hosts are updated together once and not twice.
- The canonical CBOR of a presence leaves out the two new fields if they are absent, so that signatures of older hosts still verify.
- A host of an earlier version ignores a presence with the new fields. It then does not dial that host and reads from the bucket. An earlier `kleya` cannot read an `EnrollInfo` with `format`, or the state `outdated`, shows a member with a new presence as `unreadable`, and refuses to change the keys. So the machine with the root key is updated first. The changelog says all of this.
- `SPACE_FORMAT` is in `limits.rs` of `space-core`, with a table in its comment: the number, the change that raised it, and what an older host would do.

### Tests

- `format` one below, equal to and one above `SPACE_FORMAT`; no record; a record that is damaged, signed by a member, of another Space, rolled back, or deleted after a host has seen it.
- Before a grant: each row of the table, for a local mount and for a Node. A daemon that names 4,294,967,295 changes nothing. Two commands that raise the record at the same time. A store that fails: no grant is signed.
- Two daemons that publish at the same time, one of them newer, with a pause after each request of the older one: in no order does the older one replace a root of the newer one. The same for a rename in `shared/` and for a claim.
- A newer host with a grant that is limited to a workspace: the owner's older mount notices it, does not take the workspace over, and shows nothing of it that it cannot read.
- An outdated host with a root that it cannot read repairs nothing, and `gc`, `recover`, `revoke` and `rotate-keys` of an outdated `kleya` change nothing.
- An outdated host: edits are flushed, commits arrive at a newer host as a contribution, `ws release` works, `ws attach` of a workspace of another host exits `2`, a plain unmount fails while shared changes wait, and one with `--offline` keeps them. After a start with the current format, its branches are published and a diverged one is kept beside the stored one.
- A host that was away while the format was raised: with edits, with a workspace that was taken over, and with a claim.
- `kleya status` with an outdated Space for longer than `STATUS_BUCKET_SILENT_SECONDS`: one problem, of kind `revision`.
- A fake `kleya-spaced` of another build that answers `invalid` to a request that it does not know, `invalid` for another reason, which stays exit `2`, and in a form that cannot be read; the same with the same build, with no `kleyad`, and with a `kleyad` that does not answer. The same for a Node. `exec` with a daemon that does not know `host_files` still goes on.
- `members` with a presence with and without the new fields, and the key exchange with each.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Fold the Type changes into the schema of the spaces.
3. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **[Make `jj` safe and complete in a Space](2026-12-27-jj_first_class.md)** changes which refs a host shares. Format 2 covers it.
- **[See the state of all Nodes at once](2026-12-26-node_health.md)** owns `kleya status`. The problem `revision` is there already. That change spec quotes the same table and does not change the rows `revision` and `bucket`, so the order of the two does not matter.

---

## Assumptions and open questions

**Assumptions**

- Hosts from before format 2 do not read the record. One that is attached goes on as before until its grant ends or its daemon does, and then gets no new grant until it is updated. The changelog of the release asks once more to update all hosts together. From then on it does not have to be read for this.
- An older host can go on storing its own workspaces. A change for which that is not true would need a stricter rule.

**Decisions**

- *A number for the format, not the build.* **`SPACE_FORMAT` changes only if an older host could do harm.** Builds differ all the time during development, and refusing those would stop every Space at each update.
- *A record of its own.* **Not a field in the roots.** An older host cannot read a root with fields that it does not know, and a field that nobody has verified could be used by a limited Node to stop all others.
- *The root key writes it, before a grant.* **Not the first newer host that publishes.** A Node usually has a grant for its workspaces only and may not say anything for the whole Space. It is also the host that is newest most often, while the owner's own mount has run for weeks. Its leases, claims and contributions would be of a new format and nothing would warn that mount. With the root key as the only writer, the record needs no grant, no time and no rule about who may repair it.
- *Access for a newer host raises the format.* **Not its first change.** It can store something at any moment after that. A newer host that only reads raises it too, which costs the older ones an update that they need soon anyway.
- *A daemon that does not know the format gets no new grant.* **Also if it has edits.** They stay in its local store, and the updated daemon goes on with them. An outdated one that knows the format does get a grant, because it does no harm.
- *An outdated host does not apply shared data either.* **It keeps what it had.** Data of a later format can mean something else, and nobody can test an old program with later changes.
- *No translation and no older format on request.* **Hosts are updated.** Kleya has no release yet that must be supported for long, and two formats at once would double the tests of every shared record.
- *The format is never lowered.* **A Space that was used with a newer Kleya stays with it.** Going back would need a translation too.
- *No comparison before each request.* **Only after a failure.** Most requests work between neighbouring builds, and a mounted Space must stay usable after `kleya update`.

**Open questions**

- *Should `kleya node update` also bring `kleya` and `kleya-spaced` of a Node to the new build?* It updates `kleyad` and `kleya-noded` only, and from a Mac the binaries for a Linux Node have to be named by hand. **Recommendation:** yes, in a change of its own. Until then the messages here name the commands that exist.

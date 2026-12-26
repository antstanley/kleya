# Change: `kleya space init` never makes a second Space in a prefix

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** `.specs/spaces/`, `.specs/07-error-model.md`

`kleya space init` looks at the prefix in the bucket before it writes anything, on this host or there. It refuses a prefix that holds a Space or parts of one, and one that it cannot look at. It reports success only when the manifest is stored. If an `init` ends in between, the same command finishes it with the same root key. A Space without a manifest cannot be mounted.

This change builds on the change "`kleya space init` never replaces a Space" (`merged/2026-12-26-space_init_keeps_keys.md` on the branch `fix/space-init-keeps-key`), which is implemented there and settles what `init` does with the files on the host. The "Current text" below is that of this branch where it differs from `main`.

---

## Motivation

- **The message for a prefix in use does not help.** It is `object already exists: 'manifest.sealed'`. By then a new root key and a configuration are on the host. They open nothing, and the next `init` is refused because of them.
- **A second Space gets into the prefix of a first.** If the upload of the manifest failed, the first Space works all the same, because `kleya space mount` takes the default settings when there is no manifest. A second `init` in this prefix then succeeds. When its owner runs `kleya space rotate-keys`, the commands of the first owner fail.
- **`init` reports success with nothing in the bucket.** Without a `kleya-spaced` that can be used, it prints `initialized space 'work'` and exits `0`. A hint on stderr says otherwise, and a script does not see it.
- **The way on after a failed upload is long.** The user moves two files away and gets another key. If the first upload had arrived after all, the second `init` is refused and the files have to be moved back.
- **The settings of a Space without a manifest are lost without a word.** `--vcs jj` is stored only in the manifest. Without it, workspaces are made for `git`.

---

## Affected spec pages

| Page | Change |
|---|---|
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | What `init` checks, in which order it writes, how it is finished; `mount` without a manifest; the worker request `init-check` |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | What makes a prefix empty |
| [`07-error-model.md`](../07-error-model.md) | Exit codes of `init` |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | `WorkerRequest`, `WorkerResponse` |

User documentation: [`docs/spaces.md`](../../docs/spaces.md) (what `init` does), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`space init`), [`docs/configuration.md`](../../docs/configuration.md) (when `init` accepts an existing file), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Add)

After the layout of the bucket:

> **Empty prefix.** A prefix is empty if no object has a name of the layout above directly below it: `manifest.sealed`, `access.signed`, or anything under `access-held/`, `roots/`, `peers/`, `leases/`, `refs/`, `grants/`, `commits/`, `quarantine/`, `snapshots/` or `packlets/`. These names are the constant `SPACE_LAYOUT_NAMES`. Other objects do not count, so a prefix can hold a `README`, the empty object with which the S3 console shows a folder, or other Spaces under prefixes of their own. Deleted objects and earlier versions do not count either.
>
> `kleya-spaced` asks for each name with one `ListObjectsV2` for `<prefix>/<name>` that returns at most one key. It needs `s3:ListBucket` for this prefix only, and never asks for the bucket as a whole. A name that cannot be listed makes the answer unknown, not empty.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker` when `kleya-spaced` is installed in `capabilities.bin_dir`.

Becomes:

> stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker`. It needs `kleya-spaced` in `capabilities.bin_dir`.

Current text:

> **`init` creates and never replaces.** `kleya space init <name>` returns `ConfigInvalid` (2), whatever its other options are, if the host has `<name>.json`, `<name>.key` or `<name>.access`, or on macOS a keychain item of the service `dev.kleya.space.<name>`.

Becomes:

> **`init` creates and never replaces.** `kleya space init <name>` returns `ConfigInvalid` (2) if the host has `<name>.json`, `<name>.key` or `<name>.access`, or on macOS a keychain item of the service `dev.kleya.space.<name>`. The one exception is an `init` that did not finish, which is described below.

The rest of that paragraph stays. The paragraph after it, which begins with "`init` then creates the configuration, the key and the manifest", and the table with the column "`init` ended" are replaced by:

> `init` goes through these steps in this order:
>
> 1. **This host.** The check above, the `--key-store`, and a trusted `kleya-spaced`. Without one, `init` exits `2` and names `kleya cap enable spaces`.
> 2. **The prefix.** A worker (`init-check`) says whether the prefix is [empty](../spaces/specs/03-sparse-storage-and-s3.md#s3-prefix-layout). If it is not, `init` exits `2`. If the bucket does not exist, cannot be reached or may not be listed, it exits `74`.
> 3. **The configuration, then the key**, each only if nothing has its name. Of two `init` on one host, one goes on and the other refuses.
> 4. **The manifest**, with `If-None-Match: *`. If the store does not confirm the upload, whatever the reason, the worker reads `manifest.sealed` once. A manifest that this root key signed counts as stored, because a repeated request of its own is refused like that of another host. A manifest of another key is a refusal (`2`). Without a manifest, or if it cannot be read, `init` exits `74`.
>
> Nothing is written before step 3. Each of the two worker requests ends after `INIT_WORKER_SECONDS`, with exit `74`. stdout says `initialized space '<name>'` only after step 4, so exit `0` means that the manifest is stored.
>
> Two hosts can find the same prefix empty. The store then accepts one manifest, and the other host gets the refusal of step 4.
>
> | Prefix | Exit | Message |
> |---|---|---|
> | Holds a Space or parts of one | `2` | `'s3://my-bucket/work/' is in use: it has 'manifest.sealed'. Nothing was changed. For a new Space, use another prefix: kleya space init work --bucket my-bucket --prefix work-5c1e09ab` |
> | Cannot be looked at | `74` | `cannot tell whether 's3://my-bucket/work/' is empty: <reason>. Nothing was changed. This needs s3:ListBucket for the prefix 'work/*'` |
> | Taken by another host in step 4 | `2` | `another host has made a Space in 's3://my-bucket/work/'. The root key in '<path>' stays and opens nothing there. Set "prefix" in '<name>.json' to 'work-5c1e09ab', then run: kleya space init work --bucket my-bucket` |
> | Not known to have the manifest | `74` | `the manifest is not known to be in 's3://my-bucket/work/': <reason>. The configuration and the root key stay. To finish, run: kleya space init work --bucket my-bucket` |
>
> A printed command has every option that the user gave, each quoted for a POSIX shell, so that it works as printed. The one that follows a change of `prefix` in the file leaves out `--prefix`. The proposed prefix is the one that is in use, or the name of the Space if there is none, with the first eight digits of the new `space_id`. The name of the object found comes from `SPACE_LAYOUT_NAMES`, not from the bucket.
>
> **Finishing an `init`.** If the host has a valid `<name>.json`, its root key and no `<name>.access`, `init` does not refuse at once. It opens the key and looks at the prefix that the file names. It never makes another key.
>
> | Prefix | `init` |
> |---|---|
> | Empty | Stores the manifest and exits `0`. stderr says `finishing space '<name>' with the root key that is on this host` |
> | A manifest that this root key signed | Exits `2`: `space '<name>' is complete. To use it, run: kleya space mount <name>` |
> | No manifest and no `access.signed`, but records that open with this key | Stores the manifest, as for an empty prefix. Such a prefix is left if `manifest.sealed` was lost |
> | Anything else | Exits `2`, with the message for a prefix taken by another host |
> | Cannot be looked at | Exits `74`, with nothing changed |
>
> For the third row the worker opens up to `INIT_RECORDS_READ_MAX` objects under each of `roots/`, `leases/` and `peers/`. There must be at least one, and all of them must open.
>
> An option that is given must agree with the file, and an option that is left out is taken from it. Otherwise `init` exits `2`, names the option and the file, and changes nothing. `--vcs` is the exception: only the manifest has it, so it applies as given, and is `git` if it is left out. The messages above repeat it.
>
> A configuration without a key, or a key without a configuration, is refused as before. `init` never deletes a key. Ctrl-C ends the worker and exits `130`: before step 3 nothing was written, and later the same command finishes the Space.

At the end of the same section:

> **No mount without a manifest.** `kleya-spaced` refuses to attach a Space whose prefix has no `manifest.sealed`, before it writes there. `kleya space mount`, `kleya space attach` and every other command that attaches exit `2`: `the Space 'work' has no manifest in 's3://my-bucket/work/'. If it already holds work, check "bucket" and "prefix" in 'work.json'. If its init did not finish, run: kleya space init work --bucket my-bucket`. A daemon that already has the Space attached goes on and accepts a new grant, because the edits that it holds still have to be stored.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Modify)

In the bullet on `kleya-spaced worker`, after its first sentence:

> `init` sends two requests: `init-check`, which changes nothing and answers `init-state`, and `init`, which stores the manifest.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Revoking access and rotating keys (Modify)

Current text:

> Before anything else, each request except `init` reads `access.signed`.

Becomes:

> Before anything else, each request except `init-check` and `init` reads `access.signed`.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Assumptions and open questions (Modify)

Under Decisions:

> - *An unknown prefix is not an empty one.* **`init` fails if it cannot list.** S3 answers a read of a missing object with `403` to callers that may not list, so nothing else can tell a prefix in use from an empty one.
> - *Any part of a Space blocks `init`.* **Not only `manifest.sealed`.** A Space whose manifest was never stored or was lost can still hold work.
> - *The same command finishes an `init`.* **There is no `--resume`.** The files on the host and the prefix say what is missing, and the user who sees a failure repeats the command anyway.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> `kleya space init` returns the same code, with nothing changed, if this host already has a configuration, a root key or an access record of that name.

Becomes:

> `kleya space init` returns the same code, with nothing changed, if this host already has a Space of that name that is complete or cannot be finished, if the prefix in the bucket is in use, or if there is no `kleya-spaced` that can be used. If another host takes the prefix while `init` runs, it returns the same code and keeps the new configuration and root key. It returns `Io` (74) if it cannot tell what is in the prefix, or whether the manifest was stored. Attaching a Space that has no manifest returns `ConfigInvalid` (2).

---

## Type changes

In [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), one more item in `WorkerRequest.oneOf`:

```json
{
  "type": "object",
  "description": "Say what is in the prefix. Changes nothing.",
  "additionalProperties": false,
  "required": ["kind", "config", "subkeys"],
  "properties": {
    "kind": { "const": "init-check" },
    "config": { "$ref": "#/$defs/SpaceConfig" },
    "subkeys": { "$ref": "#/$defs/AttachSubkeys" }
  }
}
```

One more item in `WorkerResponse.oneOf`:

```json
{
  "type": "object",
  "description": "Reply to init-check, and to init if another root key signed the stored manifest (occupied). found is a name of the layout that is in use, or null if state is empty.",
  "additionalProperties": false,
  "required": ["kind", "state", "found"],
  "properties": {
    "kind": { "const": "init-state" },
    "state": { "enum": ["empty", "complete", "unfinished", "occupied"] },
    "found": {
      "enum": [
        null, "manifest.sealed", "access.signed", "access-held/", "roots/", "peers/", "leases/",
        "refs/", "grants/", "commits/", "quarantine/", "snapshots/", "packlets/"
      ]
    }
  }
}
```

The description of `access-changed` says "Reply to any request except init-check and init."

`kleya space init` has no `--json`, and gets none: its result is the exit code, and the configuration is a JSON file.

---

## Implementation notes

- **Constants** in `crates/space-core/src/limits.rs`: `INIT_WORKER_SECONDS` (60) and `INIT_RECORDS_READ_MAX` (8). `SPACE_LAYOUT_NAMES` stands beside `s3_keys` in `crates/space-core/src/crypto/kdf.rs`.
- **Listing.** `ObjectStore::list` in `crates/space-core/src/ports.rs` reads every page. The check needs `list_first(prefix, max)`, one request with `max-keys`. For `manifest.sealed` and `access.signed` the key returned has to be equal to the name, not only to begin with it. The first key in the order of the store is then the object itself, if it exists.
- **`crates/space-daemon/src/worker.rs`:** `run_init_check`, and in `run_init` the read after a failed `put_sealed`. `crates/space-daemon/src/records.rs::read_manifest` already verifies the root signature.
- **`crates/kleya-cli/src/space/init.rs`:** `find_trusted_spaced` and the check move before `create_in`. `kept_and_way_on` and the branch without `kleya-spaced` go. The options with a default value become optional in `SpaceInitArgs`, so that `init` can tell a given one from one that was left out.
- **`crates/space-daemon/src/service/attach.rs`:** `load_settings` takes defaults if there is no manifest, and it runs after `announce_grant`, which writes under `peers/`. `open_access` therefore first asks whether `manifest.sealed` exists. It does not have to open it there.
- **Platforms.** The host needs no service, so macOS, a container and a Node with systemd behave the same. On macOS, `init` finishes with the keychain item whose service is that of the name and whose account is the `space_id` in the file.

### What others can do

| Who | Can | Cannot |
|---|---|---|
| Somebody who may write to the bucket | Block an `init` with one object, or a mount by deleting the manifest. They can already delete the Space's data | Make `init` accept a manifest that the root key did not sign, or put text of their own into a message |
| A slow or silent store | Hold `init` for `INIT_WORKER_SECONDS` in each of two requests | Make it report success |

### Pull requests

1. **Look before writing.** `init-check`, the refusal of a prefix in use, exit `74` for one that cannot be listed, and exit `2` without `kleya-spaced`. Useful alone: no second Space gets into a prefix, and no refused `init` leaves files.
2. **Finish with the same key.** The read after an upload that was not confirmed, and the repeat. Until then the way on is that of `fix/space-init-keeps-key`.
3. **No mount without a manifest.** After 2, because its message names the command that finishes the Space.

Each changes the documentation of its part.

### Tests

- **Prefix:** for each name in `SPACE_LAYOUT_NAMES`, one object with it blocks `init`, and the host and the bucket are as before. `README`, `<prefix>/`, `manifest.sealed.bak`, `<prefix>-2/manifest.sealed` and `other/manifest.sealed` do not block it. One test calls every function of `s3_keys` and finds its key under a listed name, so that a new kind of object cannot be forgotten.
- **Unknown:** a store that refuses one of the lists, that has no such bucket, or that does not answer gives `74`, with no file on the host.
- **Two hosts:** both pass the check before either uploads. One exits `0`, the other `2` with its key kept. After the change of `prefix` that the message names, its printed command exits `0`.
- **Lost answer:** a store that saves the manifest and then fails gives exit `0`. One that also refuses the read gives `74`, and the repeat says that the Space is complete.
- **Repeat:** after a failed upload the same command exits `0`, and the key file has the same bytes. `--vcs jj` on the repeat is in the manifest. A different `--region` or `--prefix` exits `2` and names the option. `<name>.access` on the host, or `access.signed` in the prefix, exits `2`.
- **Boundaries:** `INIT_RECORDS_READ_MAX` − 1, exactly, and + 1 records, with one of another key at the last place that is read. A worker that answers just before and just after `INIT_WORKER_SECONDS`, with paused time.
- **Mount:** without a manifest it exits `2`, and nothing is under `peers/`. A daemon that has the Space attached accepts a new grant after the manifest is gone.
- **Ctrl-C** during the check leaves no file; during the upload it exits `130`, and the repeat finishes.
- **Permissions:** with the policy that [`kleya node provider setup aws`](2026-12-26-aws_resource_setup.md) creates for a prefix, the check gives the right answer for an empty prefix and for one in use. This needs a real S3 and runs by hand, once, before pull request 1 is merged.

---

## Merge plan

1. Merge `fix/space-init-keeps-key` first. The introduction then links to its change spec.
2. Apply the text above to the canonical pages with the pull request that implements it. In [`docs/troubleshooting.md`](../../docs/troubleshooting.md), the entry "An earlier `init` did not finish" under "`this host already has a Space`" becomes "repeat the command", and a section for a prefix in use is added.
3. In [`docs/spaces.md`](../../docs/spaces.md), step 3 of "What `init` does" no longer says "if installed".
4. [Space command output](2026-12-26-space_command_output.md) adds `profile` to the configuration. Whichever is merged second applies the rule for a repeat to it: an option that is given must agree with the file.
5. Move this document to `merged/` and its line in [`.specs/README.md`](../README.md).

---

## Assumptions and open questions

**Assumptions**

- The store honors `If-None-Match: *`. Leases already depend on it.
- `s3:ListBucket` with a condition on `s3:prefix` for `<prefix>/*` allows a list for `<prefix>/manifest.sealed`. The documentation of S3 describes the condition as a comparison with the `prefix` parameter of the request.
- Nobody makes a Space under a layout name of another one, such as the prefix `peers` in a bucket whose root is a Space. `init` does not look above its own prefix.

**Decisions**

- *Refuse without `kleya-spaced`?* **Yes.** Only it can look at the bucket and store the manifest. A Space for later use would be the case that this change removes.
- *Check that the prefix can be written?* **No, only that it can be listed.** A test object would have to be deleted again. If the upload is refused, the same command works once the permission is there.
- *Offer to take over a prefix in use?* **No.** `init` cannot know what is lost. Emptying a prefix is up to the owner of the bucket.
- *Make a new key on a repeat?* **No.** The first manifest may have been stored although its answer was lost, and then only the first key opens it.
- *Edit the file after a lost race, not start over?* **Yes.** The key was never used, so it serves for the other prefix, and no file has to be moved.
- *Mount a Space that has work but no manifest?* **Not until `init` has stored one.** Until then its `--vcs`, its ignore patterns and its copy windows are unknown.

**Open questions**

- Should the refusal of a mount without a manifest give way with an option, for a host that is offline from the owner's key? **Recommendation:** no. A Node cannot repair this, and the owner needs one command.

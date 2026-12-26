# Change: `kleya space init` never replaces a Space

**Status:** Merged · **Merged:** 2026-12-26 · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, error model

`kleya space init <name>` will refuse if this host already has a configuration, a root key or an access record of that name, and will only ever create these files. Today a second `init` replaces the root key and the `SpaceId` without a word.

---

## Motivation

`init` writes `<name>.json` and `<name>.key` by atomic replacement. A second `init` with the same name therefore destroys the only root key of the first Space, unless the user has a copy. The Space is still in the bucket, but nobody can open it as its owner, attach a host or revoke one.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`.specs/spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | Define what `init` refuses, the order in which it creates, and the way on after an interruption; three decisions |
| [`.specs/07-error-model.md`](../../07-error-model.md) | Exit code of the refusal |

No type changes. User documentation: `docs/spaces.md`, `docs/cli-reference.md`, `docs/configuration.md`, `docs/troubleshooting.md` and `skills/using-kleya/SKILL.md`.

---

## Proposed changes

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `kleya space init`:

> **`init` creates and never replaces.** `kleya space init <name>` returns `ConfigInvalid` (2), whatever its other options are, if the host has `<name>.json`, `<name>.key` or `<name>.access`, or on macOS a keychain item of the service `dev.kleya.space.<name>`. It looks before it changes anything on the host or in the bucket. Every directory entry counts, also a symbolic link that leads nowhere, and `init` stops if it cannot look. The message names what is there and what the user may have wanted: `kleya space mount <name>`, a change in `<name>.json`, or another name. It proposes `mount` only if the configuration can be used and the root key is where the configuration says, as far as `init` can see without reading the key. Otherwise it names what is missing or damaged.
>
> `init` then creates the configuration, the key and the manifest, in this order and each only if nothing has its name. Of two `init` at once, one creates the Space and the other refuses. A `--key-store` that `init` cannot write to is refused before the first of them.
>
> | `init` ended | On this host | Way on |
> |---|---|---|
> | Before the key was stored | `<name>.json` alone. If storing the key failed, `init` has removed it again. A file that may not have reached the disk counts as not stored and is removed too | No key existed and nothing is in the bucket. Move the file away and repeat `init` |
> | Before the manifest was known to be stored | Configuration and key | Both stay, because the manifest may be in the bucket. Move both to another directory and repeat `init`; stderr says so if `init` could still report. A keychain item is renamed or left, and another name is used |
> | Without a `kleya-spaced` that can be used | Configuration and key, and nothing is in the bucket | `init` exits `0`, and stderr names the reason and the way on: install `kleya-spaced`, then as in the row above |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Decisions (Add)

> - *No option to replace a Space.* **`init` has no `--force`.** Moving the files away has the same effect and keeps the key.
> - *Configuration before key.* **The configuration decides which of two `init` goes on.** It has one name for every key store, while keychain items of two Spaces differ in their account. An interruption between the two also leaves no key about which somebody has to judge whether it is needed.
> - *`init` never deletes a key.* **Once both files are stored, it keeps them, also when the upload fails.** A lost answer looks like a failure, and the manifest is then in the bucket.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

After "The message for the last names the `kleya space mount` or `kleya space attach` command that delivers them.":

> `kleya space init` returns the same code, with nothing changed, if this host already has a configuration, a root key or an access record of that name.

---

## Implementation notes

1. `run_space` in `crates/kleya-cli/src/space.rs` holds `init`; it moves to `space/init.rs`. `save_space_config` and `save_key_envelope` have no other caller and become functions that only create.
2. `write_private_atomic` in `crates/kleya-cli/src/bindings.rs` gets a sibling that does not replace (`persist_noclobber`, or `link` on a macOS file system that cannot rename without replacing). Bindings, aliases and the saved access record go on replacing their files on purpose.
3. On macOS, `set_generic_password` updates an existing item. `ItemAddOptions::add` does not.
4. Tests: each file on its own, a dangling link, two `init` at once, an interruption after each step, a key store that cannot be written, a directory that cannot be synced, an upload that fails, and a host without `kleya-spaced`.

---

## Merge plan

1. Apply the blocks above and set the `**Date:**` of both pages to the merge date.
2. Here, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD`.
3. Move this file to `.specs/changes/merged/`, add one `../` to its links, and move its entry in `.specs/README.md` to Merged.

---

## Assumptions and open questions

**Assumptions**

- The directory of the configuration is on a file system that can create a name exclusively, by `renameat2`, `renamex_np` or `link`.

**Decisions**

- *The bucket.* **Not part of this change.** The manifest is already stored only if the prefix has none.

**Open questions**

- (None at this stage.)

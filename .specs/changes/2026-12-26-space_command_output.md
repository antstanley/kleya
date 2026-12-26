# Change: Give Space commands a profile, a quiet log and complete answers

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, cli, architecture-principles

A Space will remember the AWS profile that reaches its bucket. The programs of Kleya will log their own events only, unless asked for more. `kleya space attach` will say where the Space is mounted and until when, and `kleya space ws list` will show every workspace with its holder, state and branch.

---

## Motivation

- **The profile is ignored.** `kleya --profile NAME`, `KLEYA_PROFILE` and `[providers.aws] profile` reach only `kleya-node-aws`. `run_space` in `crates/kleya-cli/src/space.rs` never sees them, and `S3ObjectStore::from_config` in `crates/space-s3` uses the default credential chain of the SDK. Without `AWS_PROFILE` in the environment of every command, a Space uses the wrong account or none. `kleya-spaced` keeps the environment of the command that happened to start it.
- **Dependencies log at `info`.** Every `kleya space` command that needs the bucket prints lines of `aws_config::profile::credentials` with the SSO start URL, the account ID and the access key ID. `kleya` itself filters them. They come from `kleya-spaced worker`, whose stderr `kleya` passes on, and whose default filter is `info` for every crate (`init_tracing` in `crates/space-daemon/src/main.rs`). `kleya-noded` has the same default. `kleyad` and `kleya-node-aws` do not.
- **`kleya space attach` says too little.** It prints `attached space 'work' to node 'dev'`. Whether the Space is mounted, where, and when the grant ends has to be asked with a second command on the Node.
- **`kleya space ws list` prints names only**, and only those of this host. Who works in which workspace, and on which branch, cannot be seen anywhere, although the daemon reads all leases anyway.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Which credentials reach the bucket |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `profile`, output of `attach`, `mount` and `ws list`, request `list-workspaces` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Meaning of `--profile` for Space commands |
| [`03-configuration.md`](../03-configuration.md) | `kleya space init` reads one field of `[providers.aws]` |
| [`architecture-principles.md`](../architecture-principles.md) | Default log filters |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/spaces.md`](../../docs/spaces.md), [`docs/cli-reference.md`](../../docs/cli-reference.md) (`space init`, `attach`, `mount`, `ws list`, `--profile`), [`docs/configuration.md`](../../docs/configuration.md) (`KLEYA_PROFILE`, `RUST_LOG`) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Add)

A new section before this one:

> ## Credentials for the bucket
>
> A host reaches the bucket with the first of these that exists:
>
> 1. The scoped credentials in the `AttachSubkeys` that it was given.
> 2. The AWS profile that was selected: `--profile` or `KLEYA_PROFILE` of the command, or else `SpaceConfig.profile`. Only this profile is used. If it gives no credentials, the command fails and names the profile. Variables such as `AWS_PROFILE` and `AWS_ACCESS_KEY_ID` do not count.
> 3. The default chain of the AWS SDK: environment, `AWS_PROFILE` or the default profile, web identity, container, instance role.
>
> A profile is a name in the files of one machine. `kleya` therefore removes it from the `SpaceConfig` that it sends to a Node, and `kleya-spaced serve --system-node`, as every Node runs it, refuses a `SpaceConfig` that has one. A profile can name a program to run (`credential_process`), so the choice stays with the user of the machine. The region is that of the `SpaceConfig`, whatever the profile says.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `kleya space init`:

> **The profile of a Space.** `kleya space init` stores the profile that it uses as `profile`: that of `--profile` or `KLEYA_PROFILE`, or else `[providers.aws] profile` if no `--endpoint-url` is given. stdout then ends with `uses AWS profile 'dev'`. Without any of them nothing is stored. All later commands use the stored one, and `--profile` replaces it for one command. A daemon that runs already takes the new one from the next `mount` or `attach`. `kleya launch --space` and `kleya node harness --space` use the stored one, because their `--profile` selects the account of the compute provider. To change it for good, edit `profile` in `~/.config/kleya/spaces/<name>.json`.
>
> **What `mount` and `attach` say.** Both ask the daemon for its `Status` afterwards and print what it has, not what was asked for:
>
> ```text
> attached space 'work' to node 'dev' at /home/ec2-user/space/work
> access: agent-1, until 2026-12-27T13:47:57Z
> ```
>
> `access` is `shared-write` or the workspaces, as in `status`. A Space without a mount has `(not mounted)` instead of `at <path>`. If `Status` cannot be read, the first line ends after the Node, stderr says why, and the exit code is `0`, because the attach has succeeded. `kleya launch --space` and `kleya node harness --space` print the same two lines on stderr.
>
> **`ws list`** has one row for each workspace that has a lease in the bucket, sorted by name:
>
> | Column | Meaning |
> |---|---|
> | Workspace | `WorkspaceName` |
> | Host | `this-host`, the first 8 characters of the identifier of another host, or `-` if nobody holds it |
> | State | On this host the state that `status` shows. Otherwise `held`, `lapsed` if the grant of the holder has expired or was revoked, or `free` |
> | Mode | `strict` or `optimistic` |
> | Branch | The branch that is checked out, `(detached)`, or `-` if there is no checkout. For another host it is that of its last flush. The name comes from that host and is escaped like all text from others |
> | Commit | The first 8 characters of its commit, or `-` |
> | Updated | When the lease was last stored |
>
> ```text
> agent-1	this-host	clean	optimistic	feat/x	8d481df2	2026-12-26T13:40:11Z
> agent-2	3f2a91c0	held	strict	fix/y	f66c3a5e	2026-12-26T13:39:58Z
> old	-	free	strict	main	9e84bcda	2026-12-24T09:12:30Z
> ```
>
> The daemon answers from what it has read of the leases and contributions, which is at most one poll old, and reads nothing for this. The branch of a contribution that was not read yet is `-`. The answer has at most `WORKSPACE_PAGE_BYTES_MAX` (32 KiB) of entries, and the next request names the last one. `--json` emits `JsonList` of `WorkspaceEntry`, with the whole `holder` and `commit`. If the Space is not attached here, the command fails as it does now, and `kleya space mount` is the way to see the list.

### `.specs/02-cli-surface.md` → Global flags (Modify)

Current text:

> Optional pass-through provider profile context forwarded to the active compute plugin (never hardcoded to AWS in `kleya-core`)

Becomes:

> Optional pass-through provider profile context forwarded to the active compute plugin (never hardcoded to AWS in `kleya-core`). For `kleya space` it is the AWS profile that reaches the bucket

### `.specs/03-configuration.md` → Provider and credential consumers (Add)

> `kleya space init` reads the string `profile` of `[providers.aws]` as the default for the [profile of the new Space](../spaces/specs/06-ipc-and-daemon.md). It is the only field of a provider table that `kleya` itself uses. A value of another type is `ConfigInvalid` (2). `kleya-core` still knows nothing about the table.

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Add)

A bullet:

> - For `kleya space`, the global `--profile` names the AWS profile that reaches the bucket. See [Credentials for the bucket](../spaces/specs/03-sparse-storage-and-s3.md).

### `.specs/architecture-principles.md` → Logging shape (Modify)

Current text:

> A valid `RUST_LOG` filter wins. Otherwise the filter uses `kleya=info,warn`,
> with debug for one verbosity flag and trace for two or more.

Becomes:

> A valid `RUST_LOG` filter wins. Otherwise the filter uses `kleya=info,warn`,
> with debug for one verbosity flag and trace for two or more. Every other program of Kleya logs the crates of this workspace that it uses at `info` and everything else at `warn`. `kleya-spaced worker`, whose stderr is that of the command, logs at `warn` only. An event of a dependency can name accounts, URLs and key identifiers, so one below a warning is shown only with `RUST_LOG`, or with `-v` if it comes from `kleya` itself.

---

## Type changes

`SpaceConfig` gets one optional property:

```json
{
  "profile": {
    "type": "string",
    "minLength": 1,
    "maxLength": 128,
    "not": { "pattern": "[\\u0000-\\u001f\\u007f-\\u009f]" },
    "description": "AWS profile of this machine that reaches the bucket. Never sent to a Node."
  }
}
```

`SpaceIpcRequest` gets `list-workspaces`, and `SpaceIpcResponse` its answer:

```json
{
  "$defs": {
    "ListWorkspaces": {
      "type": "object",
      "additionalProperties": false,
      "required": ["ipc_version", "kind"],
      "properties": {
        "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
        "kind": { "const": "list-workspaces" },
        "after": { "$ref": "#/$defs/WorkspaceName" }
      }
    },
    "Workspaces": {
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "workspaces", "more"],
      "properties": {
        "kind": { "const": "workspaces" },
        "workspaces": { "type": "array", "items": { "$ref": "#/$defs/WorkspaceEntry" } },
        "more": { "type": "boolean" }
      }
    },
    "WorkspaceEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["workspace", "is_this_host", "state", "mode", "updated_at"],
      "properties": {
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "holder": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "is_this_host": { "type": "boolean" },
        "state": {
          "enum": ["clean", "pending", "flushing", "failing", "paused", "fenced", "suspended", "held", "lapsed", "free"]
        },
        "mode": { "$ref": "#/$defs/LeaseMode" },
        "branch": { "type": "string", "minLength": 1, "maxLength": 1024, "description": "Absent if HEAD is detached, there is no checkout, or the name is longer than 1,024 bytes." },
        "commit": { "type": "string", "pattern": "^([0-9a-f]{40}|[0-9a-f]{64})$", "description": "Absent without a checkout." },
        "updated_at": { "type": "integer", "minimum": 0 }
      }
    }
  }
}
```

---

## Implementation notes

Four independent pull requests:

1. **Log filters.** `init_tracing` in `space-daemon` takes the subcommand. A constant per program lists its crates, and a test compares the list with the workspace dependencies of the package, so that a new crate is not forgotten.
2. **Profile.** `S3StoreConfig` gets `profile`. With one, `from_config` sets a `ProfileFileCredentialsProvider` for that name as the credentials provider, because `ConfigLoader::profile_name` alone leaves environment credentials first in the chain. `run_space` gets the global option, and one function applies it to the loaded `SpaceConfig` before any request is built. `build_attach_grant_request` removes it for `AttachHost::Node`.
3. **Output of `attach` and `mount`.** Uses `utc()` and `describe_access()`, which exist. [Start an agent on a Node in one step](2026-12-26-node_agents.md) makes an attach mount by default. The two can be merged in any order.
4. **`ws list`.** `apply_all` in `service/contribute.rs` reads every lease that this host does not hold. It keeps the fields of each next to its ETag. `HEAD` of another host comes from its contribution, which `worktree_head` reads, and that of this host from `repo/.git/worktrees/<ws>/HEAD`.

Tests:

- `kleya space` against a fake S3 endpoint with a credentials file of two profiles: each source of the profile, their order, `AWS_ACCESS_KEY_ID` in the environment beside a selected profile, a profile that does not exist, a name of 128 and 129 characters, `launch --space` with another `--profile`, a config for a Node without the field, and `serve --system-node` with one that has it.
- stderr of `space init` with SSO and static profiles has no line below `warn`. A test feeds one `info` event of a foreign crate to each program's filter.
- `space attach` with and without a mount, and with a daemon that does not answer `Status`.
- `ws list` with two hosts: held here, held there, released, expired grant, detached `HEAD`, no checkout, a branch name with a tab and one of 1,024 and 1,025 bytes, answers of `WORKSPACE_PAGE_BYTES_MAX` and one entry more, and a Space that is not attached.

---

## Merge plan

- **Order:** none.
- **Existing Spaces** have no stored profile, so their commands go on with the default chain until `profile` is added to `~/.config/kleya/spaces/<name>.json`. [`docs/spaces.md`](../../docs/spaces.md) says so. The new property is optional. A `kleya-spaced` of an older build refuses it, but such a pair is refused by its revision already.

---

## Assumptions and open questions

**Assumptions**

- `ProfileFileCredentialsProvider` supports the same kinds of profile as the default chain does, among them IAM Identity Center, `credential_process` and `aws login`. Pull request 2 checks each of them once by hand.

**Decisions**

- *A stored profile and `AWS_PROFILE`.* **The stored one wins.** It was chosen for this bucket, while the variable is often set for something else. For compute, `AWS_PROFILE` stays ahead of the config file, because there the file is only a default.
- *Where the default comes from.* **`kleya space init` copies `[providers.aws] profile` once.** Reading it for each command would let a change made for compute move a Space to another account without a word. An existing Space therefore has to be edited by hand.
- *Environment credentials.* **Ignored once a profile is selected.** Otherwise a leftover `AWS_ACCESS_KEY_ID` decides which account is used, and nothing shows that.
- *Which workspaces to list.* **All.** The command answers who works where, and a filter for this host is a matter of `grep this-host`.
- *A lease and a host's name.* **Endpoint, as in `members` and `quarantine list`.** Handles of Nodes are known only on the machine that paired them.

**Open questions**

- *Should `profile` be renamed in a store that is not AWS?* With `--endpoint-url` it still selects credentials from the AWS files, which S3-compatible stores commonly use. **Recommendation:** keep one name.

# Architecture

Kleya consists of a few small programs. Each does one job and has only the rights and the libraries that this job needs. This page says what each program does and how they talk to each other. You need it to understand or extend Kleya, and not to use it.

Three words appear often:

- **Core** is `kleyad`, which runs on every machine and makes all connections.
- **Tier 1 capabilities** are programs that keep running beside it, one for each feature: `kleya-noded` for Nodes and `kleya-spaced` for Spaces.
- **Tier 2 plugins** are programs that run for a moment and end, for example to start a machine in AWS.

## System topology

On your machine you run `kleya`. It talks to `kleyad`, which keeps running in the background. If a Space is open, `kleya-spaced` runs too. Each Node runs a `kleyad` of its own, `kleya-noded`, and `kleya-spaced` if it has a Space.

The two `kleyad` make up to three separate connections between them, one for each purpose: pairing and control, running programs, and Spaces. Both sides only connect outwards, so no port has to be open. What is in a Space is also stored in your S3 bucket, encrypted.

![System architecture diagram showing an operator workstation on the left and a remote Node on the right. On the workstation, the kleya CLI invokes short-lived Tier 2 plugins kleya-auth-* and kleya-node-aws over stdio and talks over AF_UNIX IPC to kleyad Core and optional kleya-spaced with an owner-only loopback NFSv3 mount. In the middle, kleya-node-aws calls Cloud APIs to provision EC2 and seal secrets while three outbound iroh QUIC tunnels connect the workstation and remote kleyad daemons: kleya/core/1 for pairing and control, kleya/node/1 for execution, and kleya/space/1 for end-to-end encrypted Spaces sync. On the remote Node, kleyad uses boot-once kleya-enroll-aws to decrypt enrollment secrets, routes execution to kleya-noded in blue, and bridges kleya-spaced in green to a local loopback NFSv3 mount and shared encrypted S3 storage.](assets/architecture.svg)

**A [Library](library.md) needs no program of its own.** `kleya` checks its files on your machine and sends them to the Node, where `kleya-noded` writes them into the settings of each coding agent. Nothing keeps running for it.

## Core (`kleyad`)

- **One connection point for each machine.** Everything that Kleya sends to another machine goes through `kleyad`. It uses [iroh](https://www.iroh.computer/), which connects machines behind routers and firewalls over QUIC. All capabilities share its one UDP socket.
- **The identity of the machine.** Its keys are in `~/.config/kleya/daemon/` on your own machine and in `/var/lib/kleya/` on a Node that runs it as a system service.
- **No cloud access.** `kleyad` contains no AWS or other cloud libraries, and no code for S3 or file systems.
- **It passes on, and does not read.** `kleyad` handles pairing and control itself. Connections for Nodes go to `kleya-noded`, and those for a Space to the `kleya-spaced` of that Space.
- **Protection against floods.** A machine that has not proved who it is can send at most 64 KiB ahead, open one stream and take one place in a queue of limited length. It loses that place after 6 seconds, or 20 for a member of a Space. A source whose attempts keep failing is ignored for up to a minute.
- **Start and stop.** On your own machine, `kleya` starts `kleyad` when it needs it. It ends after 15 minutes without a capability, a connection or a command, but keeps running on a machine that is itself a paired Node. On a launched Node, systemd starts and stops it, and `kleya` never does: if it does not answer in `/run/kleya`, `kleya` waits up to 10 seconds for it to come back.
- **No files from its parent.** When it starts, it closes every open file that it has inherited, except for its standard streams.

## Tier 1 capabilities (`AF_UNIX` capability bus)

The programs on one machine talk to each other through Unix sockets. Only your user can open these, and each side checks that the other runs as the same user:

| Socket | Purpose |
|---|---|
| `<run_dir>/kleyad.sock` | Requests to `kleyad`, as JSON: facts about the machine, registering a capability, connecting to another machine, opening a stream |
| `<run_dir>/kleyad-streams.sock` | The data itself: terminals, program output, copied files and pieces of Spaces. For each stream, `kleyad` gives out a token on `kleyad.sock` that works once and for 10 seconds |
| `<run_dir>/caps/<capability>/<instance>.sock` | Commands to one capability, for example `caps/spaces/<space>.sock`. The paired controller can also reach it from its own machine, through `kleyad` |

[Capabilities & Plugins](capabilities.md) has the exact messages.

### Runtime directory resolution (`SUN_LEN` safe)

The path of a Unix socket can have at most 103 bytes on macOS and 107 on Linux. Kleya takes the first of these for `<run_dir>`:

1. The one that you name: `KLEYA_RUNTIME_DIR` for `kleya`, and `--run-dir` for the daemons.
2. `$XDG_RUNTIME_DIR/kleya`, if `$XDG_RUNTIME_DIR` is an absolute path, no symlink, yours, and has the mode `0700`.
3. `/run/kleya` with `--system-node`, otherwise `$HOME/.config/kleya/run`.

If the socket paths would be too long there, it takes `/tmp/kleya-<uid>`.

### Failure-domain isolation

Each capability is a process of its own, and on a launched Node a systemd unit of its own (`kleyad.service`, `kleya-noded.service`, `kleya-spaced@.service`). So one can fail or be updated without the others:

- **A restart of `kleyad` or `kleya-noded` does not close a Space.** You can go on reading and writing files. When `kleyad` is back, the capabilities register with it again by themselves.
- **Memory is limited.** On a launched Node, `kleyad` may use half of the memory. If it needs more, the kernel ends it and systemd starts it again. All programs that `kleya-noded` starts share 85 % of the memory, and each session has [a limit of its own](nodes.md#memory).
- **`kleya update` replaces all programs or none.** It downloads, checks and tries every new program first, and replaces `kleya` last. If the release lacks one that you have installed, it refuses.
- **`kleya update` does not close a Space.** A `kleya-spaced` that runs goes on with the old version, and the next mount uses the new one.

## Tier 2 plugins (stdio JSON-RPC)

These programs run for one task and end. They read JSON from standard input and write JSON to standard output:

| Program | Started by | Task |
|---|---|---|
| `kleya-node-<provider>` | `kleya` | Starts, lists and ends machines of a cloud provider, and sets up the account for that. Kleya has `kleya-node-aws` |
| `kleya-enroll-<provider>` | `kleyad` on a new Node | Opens the secret with which the Node pairs. Kleya has `kleya-enroll-aws`, which can reach only the instance metadata and KMS `Decrypt` |
| `kleya-auth-<name>` | `kleya` | Gets credentials that you want to give to programs on a Node. Kleya can use [many sources](credentials.md#built-in-providers) without a plugin |

[Capabilities & Plugins](capabilities.md#reference-building-tier-2-stdio-plugins) says how to write one.

### Trusted `bin_dir` policy

Kleya never searches `PATH` for its own programs. It starts them only from `bin_dir`: the directory of `kleya` itself, or the one that `capabilities.bin_dir` names. Before it starts one, it checks:

1. `bin_dir` is an absolute path and no symlink, belongs to you or root, and only its owner can write to it.
2. The program is a regular file in it and no symlink, belongs to you or root, can be executed, and only its owner can write to it.

## Post-quantum cryptography & security model

An attacker can record encrypted traffic today and try to decrypt it with a quantum computer later. Kleya therefore combines a classical method with one that is made to withstand quantum computers:

| What is protected | With | How |
|---|---|---|
| **Identity of a machine** | `Ed25519` and `ML-DSA-65` | Each machine has a key of each kind. Its fingerprint is one BLAKE3 digest, 64 hex digits long, over both public keys |
| **Pairing with a Node** | `ML-KEM-768`, `ML-DSA-65` and BLAKE3 | Both sides agree on a key. It is bound to both machines, to the connection itself, and to the proof that you chose: a secret that KMS has sealed, or a fingerprint that you have checked |
| **The owner and members of a Space** | `ML-DSA-65` and `Ed25519` | Every record of a Space that is signed has two signatures, and both must be right |
| **Keys that a Node gets for a Space** | `ML-KEM-768` and ChaCha20-Poly1305 | The Node never gets your root key. `kleya` gives it access for a limited time and sends the keys that it needs for that, encrypted for its `kleya-spaced` |
| **Contents of a Space** | ChaCha20-Poly1305 and BLAKE3 | Everything in the bucket, in the local store and on the way between machines is encrypted and protected against changes |
| **Credentials from a password store** | `ML-DSA-65` and `Ed25519` | An entry needs a signature that fits a public key [which you have saved](credentials.md#dedicated-session-items) |
| **Downloads and updates** | TLS 1.3 and BLAKE3 | `kleya` prefers the key exchange `X25519MLKEM768`, and refuses a file without a matching digest in `blake3.sum` |

[Networking & Encryption](networking.md) describes each of these exactly.

### Credential isolation

- **Your rights to start machines** are used by `kleya-node-<provider>` alone.
- **Credentials for programs on a Node** are read by `kleya`, after you have agreed. For secrets that you stored, you can [agree in advance](credentials.md#approving-secrets-in-advance). They go to the memory of `kleya-spaced`, or of `kleya-noded` for the programs of one command. They never come from the login with which you start machines.
- **The daemons** (`kleyad`, `kleya-noded`, `kleya-spaced`) never open your keychain or password store.
- **No SSH.** A launched Node has SSH switched off and checks that nothing listens on port 22. Its security group lets no connection in.

## Deep dives

- [Capabilities & Plugins](capabilities.md): the messages between the programs, and how to write your own
- [Networking & Encryption](networking.md): connections, handshakes and encryption in detail

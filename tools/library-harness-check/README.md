# Check of the Library adapters with real harnesses

`node-core::library::harness` writes what each coding harness reads: skills and MCP servers. Snapshots show that this output has not changed. Only the harness itself shows that it understands it. This check attaches a Library to a home directory that already has settings, starts real harnesses there and compares what two recording MCP servers got with what the Library defines, among them values with quotes, `$(…)` and backquotes. At the end it removes the Library, and the settings must be there as before.

Run it by hand on a throwaway Linux host, or on macOS, after a change to an adapter, to `launcher.rs` or to the merge of configuration files, and record the versions and results in the [Library specification](../../.specs/nodes/specs/06-library.md#check-with-real-harnesses). CI does not run it, because it would have to download the harnesses.

## Run it

It needs Python 3.9 or later. It logs in nowhere and needs no account, and changes nothing outside the directory of `--work`. [A login for Kiro CLI](#kiro-cli-with-a-login) is an option, with rules of its own. Install the harnesses with a temporary `HOME`, so that they do not touch your own settings:

```sh
export CHECK="$(mktemp -d)"
HOME="$CHECK" npm install --prefix "$CHECK/codex" @openai/codex
cargo build -p kleya-cli --example attach_library
python3 tools/library-harness-check/check.py \
  --attach "${CARGO_TARGET_DIR:-target}/debug/examples/attach_library" \
  --path "$(dirname "$(command -v node)")" \
  --work "$CHECK/run" \
  codex="$CHECK/codex/node_modules/.bin/codex"
```

`--work` names a new directory outside every mounted Space. Give as many `NAME=BINARY` pairs as you like. The names are `claude-code`, `codex`, `opencode-1`, `opencode-2`, `grok`, `antigravity`, `kiro`, `kiro-v2` and `omp`. `kiro` and `kiro-v2` are the same program with its V3 and its V2 engine, which differ only with a login. Kiro calls a tool of the test server, the others only start it.

The script prints each point as `ok`, `FAIL` with what a server got, or `not seen`, and exits with `1` unless all are `ok`. For `not seen`, look at `<work>/<name>/output.txt`, which has the output of the harness, and at `servers.jsonl` beside it. A point that needs a login shows `not checked, needs a login` and does not count as a failure: the skills of Antigravity CLI, and everything that Kiro CLI itself has to show.

At the end, the script ends the processes that a harness left in the background. It finds them by the variable `KLEYA_LIBRARY_CHECK` in their environment, which has the directory of the run, and ends no other process. macOS does not show the environment of its own programs, such as `/bin/sleep`, so the script cannot find one of these that a harness has left.

**Ctrl-C stops the check** within seconds: it ends the harnesses, asks no model any more, and prints no points. `kill` does the same.

## Check `kleya library run`

With `--run` in place of `--attach`, the script starts each harness with `kleya library run`. It takes `claude-code`, `codex`, `opencode-1` and `opencode-2`, and the program must have its usual file name:

```sh
cargo build -p kleya-cli
python3 tools/library-harness-check/check.py \
  --run "${CARGO_TARGET_DIR:-target}/debug/kleya" \
  --path "$(dirname "$(command -v node)")" \
  --work "$CHECK/one-process" \
  claude-code="$(command -v claude)" codex="$CHECK/codex/node_modules/.bin/codex"
```

The servers get literals only, because no secret is stored here, and `run` leaves out a server whose secret is missing, which is a point too. `keeps its files without kleya` kills `kleya` beside the harness: the harness must keep the lock of its files until it ends. This point fails if a new version of a harness closes what it inherits. `opencode-2` must be refused. Record the results in the [change](../../.specs/changes/merged/2026-12-27-library_use.md#what-was-measured).

## Check secrets on this machine

`credentials.py` stores a secret in a home directory of its own and starts each harness three times: with a Library for the user, with one for a project, and with `kleya library run`. It answers the questions of `kleya` on a terminal, so nobody has to sit there. It takes `claude-code`, `codex` and `opencode-1`, needs no login, and runs only on Linux:

```sh
cargo build -p kleya-cli
python3 tools/library-harness-check/credentials.py \
  --kleya "${CARGO_TARGET_DIR:-target}/debug/kleya" \
  --path "$(dirname "$(command -v node)")" \
  --work "$CHECK/credentials" \
  claude-code="$(command -v claude)" codex="$(command -v codex)"
```

The project has a program with the name of the server, also in `node_modules/.bin`, which stands first in `PATH`. It must not be started. At the end the script looks for the secret in every file and in the arguments of every process. Record the results in the [specification](../../.specs/cli/specs/04-local-library.md#check-with-real-harnesses).

## Pinned versions

The adapters follow these versions. Check the digest before you start a program.

### Kiro CLI 3.14.0

One program in an archive. Its installer changes the startup files of the shell, so do not run it. Take the program as it is:

```sh
mkdir "$CHECK/kiro"
curl -fsSL -o "$CHECK/kiro/kiro.zip" \
  "https://prod.download.cli.kiro.dev/stable/3.14.0/kirocli-aarch64-linux.zip"
echo "e13f4ccd2465034688186ef92f06ff12779227a557e1cd18a8229f3d75f34d4b  $CHECK/kiro/kiro.zip" \
  | sha256sum --check && unzip -q "$CHECK/kiro/kiro.zip" -d "$CHECK/kiro"
```

On x86_64, take `kirocli-x86_64-linux.zip` with the digest `71ff4460f103fc482eb5e4a44906e8355b95b3ce6594f26e62f1c93744360c40`. The vendor publishes no digest that we compared these with: they are those of the files as downloaded on 2026-12-27. Then give the script `kiro="$CHECK/kiro/kirocli/bin/kiro-cli"`.

**Without a login, the check does not show that Kiro reads what Kleya writes.** `kiro-cli mcp list` only answers `You are not logged in`, so `configuration is read` is `not checked, needs a login`, like the servers and the skills. If a server is missing for any other reason, the point is `not seen` and counts as a failure. `settings after detach` and `no value ran as shell text` must be `ok`: they show what Kleya writes and removes. If a server was started although nobody is logged in, its points are compared like those of the other harnesses.

### Kiro CLI with a login

With a login, the check shows everything that the [Library Guide](../../docs/library.md#kiro) says about Kiro. Most of it needs no model: a session over the [Agent Client Protocol](https://kiro.dev/docs/cli/acp.md) starts the servers and lists the skills before any question. Only the approvals and the use of a skill cost credits: 5 short questions for each engine. Kiro is never given `--trust-all-tools`.

**On a machine where you have run `kiro-cli login`,** also a Mac:

```sh
export CHECK="$(mktemp -d)"
cargo build -p kleya-cli --example attach_library
python3 tools/library-harness-check/check.py \
  --attach "${CARGO_TARGET_DIR:-target}/debug/examples/attach_library" \
  --work "$CHECK/run" --model qwen3-coder-next \
  --stored-login kiro --stored-login kiro-v2 \
  kiro="$(command -v kiro-cli)" kiro-v2="$(command -v kiro-cli)"
```

- **`--no-model`** leaves out the questions, so the run costs nothing. Without it, the script first prints how many questions it asks.
- **`--model`** takes a name from `kiro-cli chat --list-models`, which also shows what each costs. `qwen3-coder-next` was the cheapest on 2026-12-28 and good enough.
- **Your login stays where it is.** Kiro runs with your real home directory, because it finds its login there. The script does not read it. The files of Kleya go to a directory of the run, which Kiro gets in [`KIRO_HOME`](https://kiro.dev/docs/configuration.md).
- **Kiro itself writes outside `--work`.** Beside its login, in `~/Library/Application Support/kiro-cli` or `~/.local/share/kiro-cli`, it keeps its database and small state files, as in every session. V2 also makes an empty directory there for each agent of the check, and the script removes these.
- **Kiro may copy sign-ins.** By its documentation, V3 copies existing sign-ins to MCP servers into a new `KIRO_HOME`. The script removes each `KIRO_HOME` at the end, also after Ctrl-C. After `kill -9` or a crash of the machine, remove `$CHECK` yourself.
- **Updates, telemetry and memory of Kiro are off** in the check, because Kiro does not see your own settings there.
- **Your own settings are compared** before and after: `~/.kiro/settings`, `~/.kiro/skills`, `~/.kiro/agents` and `~/.agents/skills`. The last line must say `unchanged`. If you use Kiro at the same time, a difference can be your own.
- **V3 also reads your own `~/.agents/skills`.** The script compares only their names, but `acp-*.jsonl` in the directory of the run has their descriptions. Delete `$CHECK` at the end, and do not publish these files.

Every point must be `ok`. If `configuration is read` says that nobody is logged in, run `kiro-cli login`. Some say what Kiro does *not* do, such as `mcp.json with comments` for V2. If such a point fails, Kiro has changed, so correct the guide. `not checked, this user has none` means that you have no skill in `~/.agents/skills`.

**On a throwaway Node, with a key.** `--login kiro` and `--login kiro-v2` give Kiro the key in `KIRO_API_KEY`, and a home directory of its own. Kiro gives an API key [only to paid plans](https://kiro.dev/docs/getting-started/authentication.md), and an administrator may have to allow it. This way checks the servers, the skills and the approvals, and not the points that need a session over ACP. It always asks a model, so it does not take `--no-model`.

1. On your own machine, store the key, then open a shell on the throwaway Node that has it. Kleya puts the key into no file on the Node and into no command line:

   ```sh
   kleya creds store kiro --variable KIRO_API_KEY
   kleya connect <node> --preset kiro
   ```

2. In that shell, in a checkout of this repository, set `CHECK` and build `attach_library` as [above](#run-it), and fetch Kiro as in the section before this one.
3. Run the command above with `--login` in place of `--stored-login`, and with `kiro="$CHECK/kiro/kirocli/bin/kiro-cli"` and the same for `kiro-v2`.
4. Only `configuration is read` may stay `not checked, needs a login`, if the list does not accept an API key. If the key was refused, the points of servers and skills are `not seen`, and `output.txt` has the reason. The script replaces the key there by `[key]`.
5. Then delete `$CHECK`, which has the sessions of Kiro, and leave the shell.

This way has been tried only with a stand-in for Kiro, not with a key.

Record the results in the [Library specification](../../.specs/nodes/specs/06-library.md#check-with-real-harnesses).

### OMP 19.8.14

One program from the release on GitHub. It needs no installer, no login and no model:

```sh
mkdir "$CHECK/omp"
curl -fsSL -o "$CHECK/omp/omp" \
  "https://github.com/can1357/oh-my-pi/releases/download/v19.8.14/omp-linux-arm64"
echo "443d295404a20375635343310c8d74aa1edb95f807e10b70ff26416da48a2432  $CHECK/omp/omp" \
  | sha256sum --check && chmod +x "$CHECK/omp/omp"
```

On x86_64, take `omp-linux-x64` with the digest `91383cac9bee60ff5c4c8434a4121766828c4b1e2639c5ef4e0a85637c6a725a`. Then give the script `omp="$CHECK/omp/omp"`.

Every point must be `ok`: `omp read mcp://` lists the resources of all servers, so it starts each of them, and `omp read skill://<name>` prints a skill. The test server has no resources, so an empty list or a message about that in `output.txt` is right. If `stdio, hostile value` or `http, literal headers` fails with a value of `HOME` or without a header, OMP has resolved a literal, and the adapter is wrong for this version.

## Files

| File | Content |
|---|---|
| `check.py` | Writes the Library, prepares one home directory for each harness, starts it and compares |
| `kiro.py` | The points that only Kiro CLI has, and its sessions over ACP |
| `one_process.py` | The points of `--run` |
| `credentials.py` | Secrets for servers on this machine, with a script of its own |
| `test_check.py` | Tests of the script itself with a stand-in for Kiro. Run `python3 tools/library-harness-check/test_check.py` after a change to it. CI does not |
| `server.py` | MCP server over stdio and Streamable HTTP that records how it is started and called |
| [`attach_library.rs`](../../crates/kleya-cli/examples/attach_library.rs) | Attaches a Library to a home directory with the store that `kleya-noded` uses, or removes it |

# Check of the Library adapters with real harnesses

`node-core::library::harness` writes what each coding harness reads: skills and MCP servers. Snapshots show that this output has not changed. Only the harness itself shows that it understands it. This check attaches a Library to a home directory that already has settings, starts real harnesses there and compares what two recording MCP servers got with what the Library defines, among them values with quotes, `$(…)` and backquotes. At the end it removes the Library, and the settings must be there as before.

Run it by hand on a throwaway Linux host after a change to an adapter, to `launcher.rs` or to the merge of configuration files, and record the versions and results in the [Library specification](../../.specs/changes/2026-12-26-node_library.md#check-with-real-harnesses). CI does not run it, because it would have to download the harnesses.

## Run it

It needs Python 3.9 or later. It logs in nowhere and needs no account, except [with `--login`](#kiro-cli-with-a-login), and changes nothing outside the directory of `--work`. Install the harnesses with a temporary `HOME`, so that they do not touch your own settings:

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

`--work` names a new directory outside every mounted Space. Give as many `NAME=BINARY` pairs as you like. The names are `claude-code`, `codex`, `opencode-1`, `opencode-2`, `grok`, `antigravity`, `kiro`, `kiro-v2` and `omp`. `kiro` and `kiro-v2` are the same program with its V3 and its V2 engine, which differ only with a login.

The script prints each point as `ok`, `FAIL` with what a server got, or `not seen`, and exits with `1` unless all are `ok`. For `not seen`, look at `<work>/<name>/output.txt`, which has the output of the harness, and at `servers.jsonl` beside it. A point that needs a login shows `not checked, needs a login` and does not count as a failure: the skills of Antigravity CLI, and everything that Kiro CLI itself has to show.

At the end, the script ends the processes that a harness left in the background. It finds them by the home directory of the run.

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

**Without a login, the check does not show that Kiro reads what Kleya writes.** `kiro-cli mcp list global` only answers `You are not logged in`, so `configuration is read` is `not checked, needs a login`, like the servers and the skills. If a server is missing for any other reason, the point is `not seen` and counts as a failure. `settings after detach` and `no value ran as shell text` must be `ok`: they show what Kleya writes and removes. If a server was started although nobody is logged in, its points are compared like those of the other harnesses.

### Kiro CLI with a login

`--login kiro` and `--login kiro-v2` give Kiro the key in `KIRO_API_KEY` and start every server. Then they ask a model for a word that is only in the text of each skill, which costs a few credits of the account. Each run has a home directory of its own, so a login with `kiro-cli login` is not used. Kiro gives an API key [only to paid plans](https://kiro.dev/docs/getting-started/authentication.md), and an administrator may have to allow it.

1. On your own machine, store the key, then open a shell on the throwaway Node that has it. Kleya puts the key into no file on the Node and into no command line:

   ```sh
   kleya creds store kiro --variable KIRO_API_KEY
   kleya connect <node> --preset kiro
   ```

2. In that shell, in a checkout of this repository, set `CHECK` and build `attach_library` as [above](#run-it), and fetch Kiro as in the section before this one.
3. Run the check with both engines:

   ```sh
   python3 tools/library-harness-check/check.py \
     --attach "${CARGO_TARGET_DIR:-target}/debug/examples/attach_library" \
     --work "$CHECK/run-login" --login kiro --login kiro-v2 \
     kiro="$CHECK/kiro/kirocli/bin/kiro-cli" kiro-v2="$CHECK/kiro/kirocli/bin/kiro-cli"
   ```

4. Every point must be `ok`, for both names. Only `configuration is read` may stay `not checked, needs a login`, if the list does not accept an API key: servers that got the right values show the same. A point of a server or a skill that is `not seen` is a failure here. If the key was refused, all of them are, and `output.txt` has the reason. If the HTTP servers of `kiro-v2` are missing, perhaps with its skills, but not its stdio servers, the V2 engine probably refuses `http://127.0.0.1`, which is an open question of the [change spec](../../.specs/changes/2026-12-27-library_harnesses.md#assumptions-and-open-questions).
5. Record the result, and correct "What is not checked yet" in the [Library Guide](../../docs/library.md#what-is-not-checked-yet). Then delete `$CHECK`, which has the sessions of Kiro, and leave the shell.

The script replaces the key in `output.txt` by `[key]`. The option has been tried only with a stand-in for Kiro, not with an account. A tool call by a model is not part of it.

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
| `server.py` | MCP server over stdio and Streamable HTTP that records how it is started and called |
| [`attach_library.rs`](../../crates/kleya-cli/examples/attach_library.rs) | Attaches a Library to a home directory with the store that `kleya-noded` uses, or removes it |

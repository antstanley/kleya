# Check of the Library adapters with real harnesses

`node-core::library::harness` writes what each coding harness reads: skills and MCP servers. Snapshots show that this output has not changed. Only the harness itself shows that it understands it. This check attaches a Library to a home directory that already has settings, starts real harnesses there and compares what two recording MCP servers got with what the Library defines, among them values with quotes, `$(…)` and backquotes. At the end it removes the Library, and the settings must be there as before.

Run it by hand on a throwaway Linux host after a change to an adapter, to `launcher.rs` or to the merge of configuration files, and record the versions and results in the [Library specification](../../.specs/changes/2026-12-26-node_library.md#check-with-real-harnesses). CI does not run it, because it would have to download the harnesses.

## Run it

It needs Python 3.9 or later. It never logs in, needs no account, and changes nothing outside the directory of `--work`. Install the harnesses with a temporary `HOME`, so that they do not touch your own settings:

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

`--work` names a new directory outside every mounted Space. Give as many `NAME=BINARY` pairs as you like. The names are `claude-code`, `codex`, `opencode-1`, `opencode-2`, `grok`, `antigravity` and `omp`.

The script prints each point as `ok`, `FAIL` with what a server got, or `not seen`, and exits with `1` unless all are `ok`. For `not seen`, look at `<work>/<name>/output.txt`, which has the output of the harness, and at `servers.jsonl` beside it. Antigravity CLI lists its skills only after a login, so they are not checked.

At the end, the script ends the processes that a harness left in the background. It finds them by the home directory of the run.

## Pinned versions

These were chosen for the last check. Check the digest before you start a program.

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
| [`attach_library.rs`](../../crates/kleya-cli/examples/attach_library.rs) | Attaches a Library to a home directory with the store of `kleya-noded`, or removes it |

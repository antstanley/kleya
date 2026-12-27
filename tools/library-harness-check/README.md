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

`--work` names a new directory outside every mounted Space. Give as many `NAME=BINARY` pairs as you like. The names are `claude-code`, `codex`, `opencode-1`, `opencode-2`, `grok` and `antigravity`.

The script prints each point as `ok`, `FAIL` with what a server got, or `not seen`, and exits with `1` unless all are `ok`. For `not seen`, look at `<work>/<name>/output.txt`, which has the output of the harness, and at `servers.jsonl` beside it. Antigravity CLI lists its skills only after a login, so they are not checked.

## Files

| File | Content |
|---|---|
| `check.py` | Writes the Library, prepares one home directory for each harness, starts it and compares |
| `server.py` | MCP server over stdio and Streamable HTTP that records how it is started and called |
| [`attach_library.rs`](../../crates/kleya-cli/examples/attach_library.rs) | Attaches a Library to a home directory with the store of `kleya-noded`, or removes it |

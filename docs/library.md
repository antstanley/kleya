# Library Guide

A **Library** is one definition of the skills, MCP servers and plugins that your coding harnesses should have. Without it, you repeat the same setup for every harness on every machine, because each one has its own place and format for MCP servers.

This release can write and check a Library with `kleya library check`. It cannot install one on a Node yet.

## Quick start

Create `~/.config/kleya/libraries/team/library.toml`:

```toml
version = 1
name = "team"

[skills.review]
path = "skills/review"

[mcp.issues]
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
```

Put a skill at `skills/review/SKILL.md` beside it:

```markdown
---
name: review
description: Reviews a change before it is merged.
---

Read the diff and look for missing tests.
```

Then check it:

```bash
kleya library check team
```

The argument is a name, which means `~/.config/kleya/libraries/<name>/` and must be the `name` in its manifest, or a path. A path contains a `/`, so write `./team` for a directory that is here.

`check` contacts no other host and changes nothing. It prints:

- the **digest**, which covers every file and server. Two Libraries with the same digest are the same;
- each skill, and each server with its command or URL, its header names and its credentials;
- where each harness would get them;
- **notes** about what is accepted but deserves a look, such as a skill that runs a command when it is loaded.

Read the commands and the notes before you use a Library that someone else wrote. An MCP server runs with all rights of your user. `check` applies the rules below, but it cannot tell whether a program is harmless.

## `library.toml`

| Entry | Meaning |
|---|---|
| `version` | `1` |
| `name` | Lower-case letters, digits and `-`, a letter first, at most 32. Not `kleya-library` |
| `harnesses` | Harnesses that get the Library. Default: all of `claude-code`, `codex`, `opencode`, `grok` and `antigravity` |
| `[skills.<label>]` | `path` to a skill, or to a directory whose children are all skills |
| `[mcp.<name>]` | One MCP server, see below |
| `[plugins.<label>]` | `path` to a plugin, see below |

Unknown fields and duplicate keys are errors.

### MCP servers

A server is either a program that the harness starts, or a URL (Streamable HTTP):

```toml
[mcp.issues]
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
env = { LOG_LEVEL = "warn", ISSUES_TOKEN = { credential = "github" } }
cwd = "work"

[mcp.docs]
url = "https://mcp.example.com/docs"
headers = { X-Tenant = "public" }
bearer = { credential = "docs" }
harnesses = ["claude-code", "codex", "opencode", "grok"]
```

| Field | Rule |
|---|---|
| `command` | A name on the `PATH`, or an absolute path |
| `cwd` | A directory below the home directory of the Node |
| `url` | `https://`, or `http://` for a loopback host. No user name, password or fragment |
| `harnesses` | Limits the server to some of the harnesses of the Library |
| `floating` | `true` accepts a program without an exact version |

**Pinned programs.** `npx`, `bunx`, `pnpm dlx`, `uvx` and `pipx run` need an exact version (`name@1.2.3`, or `name==1.2.3` for Python), and `docker run` and `podman run` an image digest. Otherwise two Nodes with the same Library could run different programs. If you accept that, set `floating = true`. An exact version does not pin the dependencies of the package.

**Text is literal.** Harnesses replace different placeholders, so `{{`, `{env:`, `{file:` and a `$` before a name are refused in `command`, `args`, `env`, `cwd`, `url` and `headers`.

### Credentials

Never write a secret into a Library. Write `{ credential = "NAME" }` instead, where `NAME` is one of these:

| Name | Meaning |
|---|---|
| `github`, `gcp`, `cloudflare` | The value of this [session preset](credentials.md) |
| `aws`, `azure` | One value of this session preset. It needs a `variable`, such as `{ credential = "aws", variable = "AWS_SESSION_TOKEN" }` |
| Any other name, such as `docs` | A secret that you store on your own machine under this name. Lower-case letters, digits and `-`, a letter first, at most 32 |

`variable` is an error for every name except `aws` and `azure`, because the others stand for one value. The presets `agent` and `git` are refused. You can [store](credentials.md#stored-secrets) such a secret with `kleya creds store`, but this release has no command that delivers one to a server. `check` accepts the names, and does not look whether a secret exists.

A literal value is refused if the name of the variable, header or query parameter ends with `TOKEN`, `SECRET`, `PASSWORD`, `API_KEY` or `PRIVATE_KEY`, and for `Authorization`, `Proxy-Authorization` and `Cookie`. `args` are not checked. They show in the list of processes, so keep secrets out of them.

Antigravity CLI reads only literal headers. Leave it out with `harnesses` for a server that needs a credential in a header.

### Skills

Skills follow the [Agent Skills](https://agentskills.io/specification) format. Two things are refused, because Claude Code would run code from them without a question: files and directories whose name begins with `.`, and the frontmatter field `hooks`. The `name` in `SKILL.md` decides where a skill is installed, and no two skills may share it.

### Plugins

A plugin is a package in the vendor-neutral [Agent Plugins](https://agent-plugins.org/specification) 1.x format, with a `plugin.json` at its root. Kleya takes its skills and MCP servers, which every supported harness can use.

```toml
[plugins.deploy]
path = "plugins/deploy"
omit = ["hooks"]

[plugins.deploy.mcp.deployment-api]
bearer = { credential = "deploy" }
harnesses = ["claude-code", "codex", "opencode", "grok"]
```

What some harness does not support is refused until you leave it out with `omit`:

| `omit` entry | Leaves out |
|---|---|
| `hooks` | `hooks.json` |
| `extensions` | Parts for a single client: fields `extensions`, and root directories with a `.` in their name |
| `mcp.<server>` | One server, for example one with the transport `sse` |

A table `[plugins.<label>.mcp.<server>]` adds credentials (`env`, `headers`, `bearer`), `harnesses` or `floating` to a server of the plugin. It cannot replace what the plugin sets.

A package that has only `.claude-plugin/plugin.json` is not a neutral plugin. You can use its `skills/` directory in `[skills.<label>]` and declare its servers yourself.

## Files

- All contents are below the directory of the Library. To use a skill from a Git repository, copy it there or add a submodule. `.git` and `.DS_Store` are left out.
- Symlinks and special files are refused. Paths are printable ASCII without `\`, and no two differ only by case.
- Everything belongs to you or `root` and is not writable by your group or others. If `check` complains, run `chmod -R go-w <directory>`.
- The Library is not in a mounted Space, because every host that can write to the Space could change it.
- A Library has at most 16 MiB, 4,096 files, 128 skills, 32 servers, 32 plugins and 32 credentials.

#!/usr/bin/env python3
"""Run the real output of the Library adapters in real harnesses.

Each harness gets a home directory with settings of a user, into which `attach_library` attaches a
Library as `kleya-noded` does, and a clean environment. At the end the Library is removed again.
Two servers record how they are started and called. Nothing logs in, unless --login gives a harness
the key of an account, and nothing outside the directory of --work is changed. See README.md.
"""

import argparse
import concurrent.futures
import json
import os
import pathlib
import select
import shutil
import signal
import subprocess
import sys
import threading
import time

sys.dont_write_bytecode = True  # Keeps the repository clean.
import server  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
SECRET = "a 'b' \"c\" $(touch pwned) `touch pwned` $HOME ${HOME} \\ *"
# Without the characters `"`, `\`, `$` and `{`: Claude Code expands `${HOME}` in the value of a
# variable once more, and OpenCode 1 puts the value into the text of its JSON file.
# It begins with `!`, because OMP runs such a value if it stands in the wrong place.
HEADER_SECRET = "!touch pwned; a 'b' `touch pwned` }()[]<>|;&*?#%=~+/,.:!@^_- z"
# Literals that OMP would replace, run or leave out if they were written as they are.
LITERALS = {
    "CHECK_LITERAL": "literal",
    "CHECK_LITERAL_NAME": "HOME",
    "CHECK_LITERAL_COMMAND": "!touch pwned; echo it's",
    "CHECK_LITERAL_EMPTY": "",
}
LITERAL_HEADERS = {
    "X-Check-Literal": "literal",
    "X-Check-Name": "HOME",
    "X-Check-Command": "!touch pwned; echo it's",
}
ARGUMENT = "x 'y' \"z\" $(touch pwned) `touch pwned` $1 *"
WAIT_SECONDS = 45
LOGIN_WAIT_SECONDS = 180  # A model answers.
LOGIN_NEEDED = "not checked, needs a login"
# Harnesses that show a point only after a login.
LOGIN_SKILLS = ("antigravity", "kiro", "kiro-v2")
LOGIN_SERVERS = ("kiro", "kiro-v2")
# The variable with the key of an account, for each harness that --login supports.
LOGIN_VARIABLES = {"kiro": "KIRO_API_KEY", "kiro-v2": "KIRO_API_KEY"}
KIRO_NOT_LOGGED_IN = "You are not logged in"
# Only the text of a skill has its word, so a harness that knows the word has read the skill.
SKILL_WORDS = {"check-skill": "marzipan", "plugin-skill": "periscope"}
# Settings that a user had before, with comments and layout that must survive.
SETTINGS = {
    "codex": (".codex/config.toml", "# mine\nhide_agent_reasoning = true  # keep\n\n[tui]\n# x\n"),
    "grok": (".grok/config.toml", "# mine\n[ui]\n  # keep\n"),
    "opencode-1": (".config/opencode/opencode.jsonc",
                   '{\n    // mine\n    "share": "disabled", /* keep */\n}\n'),
    "opencode-2": (".config/opencode/opencode.jsonc",
                   '{\n    // mine\n    "share": "disabled", /* keep */\n}\n'),
    "antigravity": (".gemini/config/mcp_config.json", '{\n   "mcpServers": {}\n}\n'),
    "kiro": (".kiro/settings/mcp.json", '{\n   "mcpServers": {}\n}\n'),
    "kiro-v2": (".kiro/settings/mcp.json", '{\n   "mcpServers": {}\n}\n'),
    # OMP ignores a file with comments.
    "omp": (".omp/agent/mcp.json", '{\n   "disabledServers": ["mine"],\n   "mcpServers": {}\n}\n'),
}
VARIABLES = {
    "KLEYA_MCP_CHECK_STDIO__CHECK_TOKEN": SECRET,
    "KLEYA_MCP_CHECK_PLUGIN__CHECK_TOKEN": SECRET,
    "KLEYA_MCP_CHECK_HTTP__AUTHORIZATION": "Bearer " + HEADER_SECRET,
    "KLEYA_MCP_CHECK_HTTP__X_CHECK_KEY": HEADER_SECRET,
}


def write(path, text, mode=0o600):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(mode)


def inline_table(values):
    return ", ".join(f"{name} = {json.dumps(value)}" for name, value in values.items())


def write_library(root, log, port):
    """A Library with a skill, a neutral plugin and servers of every kind."""
    token = '{ credential = "check" }'
    script = json.dumps(str(HERE / "server.py"))
    python = json.dumps(sys.executable)
    write(root / "library.toml", f"""
version = 1
name = "check"

[skills.check]
path = "skills/check-skill"

[mcp.check-stdio]
command = {python}
args = [{script}, {json.dumps(str(log))}, "check-stdio", {json.dumps(ARGUMENT)}]
env = {{ {inline_table(LITERALS)}, CHECK_TOKEN = {token} }}
cwd = "my work"

[mcp.check-http]
url = "http://127.0.0.1:{port}/credential"
headers = {{ X-Check-Literal = "literal", X-Check-Key = {token} }}
bearer = {token}
harnesses = ["claude-code", "codex", "opencode", "grok", "kiro", "omp"]

[mcp.check-literal]
url = "http://127.0.0.1:{port}/literal"
headers = {{ {inline_table(LITERAL_HEADERS)} }}

[plugins.check]
path = "plugins/check"

[plugins.check.mcp.check-plugin]
env = {{ CHECK_TOKEN = {token} }}
""")
    skill = (
        "---\nname: {0}\ndescription: Checks that a harness finds {0}.\n---\n\n"
        "Say hello from {0}.\n\nThe word of this skill is {1}.\n"
    )
    text = skill.format("check-skill", SKILL_WORDS["check-skill"])
    write(root / "skills/check-skill/SKILL.md", text)
    plugin = root / "plugins/check"
    schemas = "https://agent-plugins.org/schemas/1.1.0/"
    manifest = {"$schema": schemas + "plugin.schema.json", "name": "check"}
    write(plugin / "plugin.json", json.dumps(manifest))
    text = skill.format("plugin-skill", SKILL_WORDS["plugin-skill"])
    write(plugin / "skills/plugin-skill/SKILL.md", text)
    entry = {
        "type": "stdio",
        "command": "./bin/serve",
        "args": ["${PLUGIN_ROOT}/x", "${PLUGIN_DATA}/y"],
    }
    servers = {"$schema": schemas + "mcp.schema.json", "mcpServers": {"check-plugin": entry}}
    write(plugin / "mcp.json", json.dumps(servers))
    script = f"#!/bin/sh\nexec {sys.executable} {HERE}/server.py {log} check-plugin \"$@\"\n"
    write(plugin / "bin/serve", script, 0o700)


class Run:
    """One harness with its own home directory, server and log."""

    def __init__(self, name, binary, options):
        self.name = name
        self.binary = str(pathlib.Path(binary).absolute())
        self.root = pathlib.Path(options.work) / name
        self.root.mkdir(parents=True)
        self.home = self.root / "home"
        (self.home / "my work").mkdir(parents=True)
        self.project = self.root / "project"
        self.project.mkdir()
        self.log = self.root / "servers.jsonl"
        self.output = self.root / "output.txt"
        self.extra = {}  # Points that only this harness has.
        self.http = server.http_server(self.log)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        write_library(self.root / "library", self.log, self.http.server_address[1])
        self.state = self.root / "state"
        self.settings, self.before = SETTINGS.get(name, (None, None))
        if self.settings:
            write(self.home / self.settings, self.before)
        self.store = [options.attach, self.home, self.state]
        subprocess.run([*self.store, self.root / "library"], check=True)
        path = [str(pathlib.Path(self.binary).parent), options.path, "/usr/bin", "/bin"]
        self.env = {
            "HOME": str(self.home),
            "PATH": ":".join(filter(None, path)),
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "NO_COLOR": "1",
            "DISABLE_AUTOUPDATER": "1",
            "OPENCODE_DISABLE_AUTOUPDATE": "1",
            **VARIABLES,
        }
        self.login = None  # The key of an account, only with --login.
        if name in options.login:
            self.login = os.environ[LOGIN_VARIABLES[name]]
            self.env[LOGIN_VARIABLES[name]] = self.login

    def call(self, *args, timeout=WAIT_SECONDS):
        """Run the harness without a terminal and return what it printed."""
        with subprocess.Popen(
            [self.binary, *args],
            cwd=self.project,
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        ) as process:
            try:
                text = process.communicate(timeout=timeout)[0]
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, 9)
                text = process.communicate()[0] + b"\n[stopped after the time limit]"
        text = text.decode(errors="replace")
        if self.login:
            text = text.replace(self.login, "[key]")
        with self.output.open("a") as output:
            output.write(f"$ {self.name} {' '.join(args)}\n{text}\n")
        return text

    def stop_leftovers(self):
        """End background processes of the harness, known by the home directory of this run."""
        home = f"HOME={self.home}".encode()
        for directory in pathlib.Path("/proc").glob("[0-9]*"):
            try:
                if home in (directory / "environ").read_bytes().split(b"\0"):
                    os.kill(int(directory.name), signal.SIGKILL)
            except OSError:
                continue  # Another user's process, or one that has just ended.

    def records(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def wait_for(self, *servers, seconds=15):
        """Wait until each server was started or called."""
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            seen = {record["server"] for record in self.records()}
            if seen.issuperset(servers):
                return True
            time.sleep(0.2)
        return False


def claude_code(run):
    # Print mode starts the servers and lists the skills, and then stops: nobody is logged in.
    text = run.call("-p", "hello", "--output-format", "stream-json", "--verbose")
    run.call("mcp", "list")
    return " ".join(json.loads(text.splitlines()[0]).get("skills", []))


def codex(run):
    """Ask the app server, which starts every configured server."""
    process = subprocess.Popen(
        [run.binary, "app-server"],
        cwd=run.project,
        env=run.env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    client = {"name": "kleya-check", "title": "check", "version": "1"}
    requests = [
        {"id": 1, "method": "initialize", "params": {"clientInfo": client}},
        {"method": "initialized"},
        {"id": 2, "method": "skills/list", "params": {"cwds": [str(run.project)]}},
        {"id": 3, "method": "mcpServerStatus/list", "params": {}},
    ]
    text = b""
    try:
        for request in requests:
            process.stdin.write(json.dumps(request).encode() + b"\n")
            process.stdin.flush()
        deadline = time.monotonic() + WAIT_SECONDS
        while time.monotonic() < deadline and b'"id":3' not in text:
            if select.select([process.stdout], [], [], 0.5)[0]:
                chunk = os.read(process.stdout.fileno(), 65536)
                if not chunk:
                    break
                text += chunk
    finally:
        os.killpg(process.pid, 9)
        process.wait()
    text = text.decode(errors="replace")
    run.output.write_text(text)
    return text


def opencode_1(run):
    run.call("mcp", "list")
    return run.call("debug", "skill")


def opencode_2(run):
    try:
        # The first answer can come before its background service has read the configuration.
        for _ in range(4):
            if "check-http" in run.call("mcp", "list"):
                break
            time.sleep(1)
        run.wait_for("check-stdio", "check-plugin", "/credential", "/literal")
        for _ in range(4):
            text = run.call("api", "get", "/api/skill")
            if "check-skill" in text:
                break
            time.sleep(1)
        return text
    finally:
        run.call("service", "stop")


def grok(run):
    run.call("mcp", "doctor", "--json")
    return run.call("inspect", "--json")


def antigravity(run):
    run.call("mcp", "list")
    return run.call("-p", "hello", "--print-timeout", "20s")


def kiro(run):
    """Without a login, Kiro shows nothing: even its list of servers asks for one."""
    text = run.call("mcp", "list", "global")
    names = ("check-stdio", "check-http", "check-literal", "check-plugin")
    missing = [name for name in names if name not in text]
    result = f"not seen: {', '.join(missing)}" if missing else "ok"
    if missing and KIRO_NOT_LOGGED_IN in text:
        result = LOGIN_NEEDED
    run.extra["configuration is read"] = result
    if not run.login:
        return []
    # Starts every server before the question, which goes to a model.
    engine = "--v2" if run.name == "kiro-v2" else "--v3"
    question = f"Load the skills {' and '.join(SKILL_WORDS)}. Answer with the word that each names."
    options = ("--no-interactive", "--require-mcp-startup")
    text = run.call("chat", engine, *options, question, timeout=LOGIN_WAIT_SECONDS)
    return [name for name, word in SKILL_WORDS.items() if word in text.lower()]


def omp(run):
    # A list of the resources waits for every configured server. It needs no model.
    run.call("read", "mcp://")
    run.wait_for("check-stdio", "check-plugin", "/credential", "/literal")
    # An error names every skill, so only the text of a skill shows that it was found.
    names = ("check-skill", "plugin-skill")
    texts = {name: run.call("read", f"skill://{name}") for name in names}
    return [name for name, text in texts.items() if f"Say hello from {name}." in text]


HARNESSES = {
    "claude-code": claude_code,
    "codex": codex,
    "opencode-1": opencode_1,
    "opencode-2": opencode_2,
    "grok": grok,
    "antigravity": antigravity,
    "kiro": kiro,
    "kiro-v2": kiro,
    "omp": omp,
}


def detach(run):
    """Remove the Library. What the harness wrote beside it is not Kleya's to judge."""
    done = subprocess.run(run.store, stderr=subprocess.PIPE, text=True)
    if done.returncode:
        return f"FAIL {done.stderr.strip()}"
    left = [str(p) for p in run.home.rglob("SKILL.md") if p.parent.name.endswith("-skill")]
    if left:
        return f"FAIL {left}"
    if not run.settings:
        return "ok"
    text = (run.home / run.settings).read_text()
    if text == run.before:
        return "ok"
    lost = [line for line in run.before.splitlines() if line not in text.splitlines()]
    if lost or "check-stdio" in text:
        return f"FAIL {json.dumps(text)}"
    return "ok"


def verify(run, skills):
    """The outcome of each point: ok, FAIL with a reason, or 'not seen'."""
    records = run.records()

    def outcome(server, expected):
        found = [r for r in records if r["server"] == server]
        if not found:
            return LOGIN_NEEDED if run.name in LOGIN_SERVERS and not run.login else "not seen"
        wrong = [r for r in found if any(r[key] != value for key, value in expected.items())]
        return f"FAIL {json.dumps(wrong[0])}" if wrong else "ok"

    contents = next(run.state.glob("library/*/plugins/check"), None)
    data = run.state / "library/data/check"
    results = {
        "stdio, hostile value": outcome("check-stdio", {
            "args": [ARGUMENT],
            "cwd": str(run.home / "my work"),
            "env": {"CHECK_TOKEN": SECRET, **LITERALS},
        }),
        "stdio of a plugin": outcome("check-plugin", {
            "args": [f"{contents}/x", f"{data}/y"],
            "cwd": str(contents),
            "env": {"CHECK_TOKEN": SECRET, "PLUGIN_ROOT": str(contents), "PLUGIN_DATA": str(data)},
        }),
        "http, literal headers": outcome("/literal", {"headers": LITERAL_HEADERS}),
    }
    if run.name != "antigravity":
        results["http, credential"] = outcome("/credential", {"headers": {
            "Authorization": "Bearer " + HEADER_SECRET,
            "X-Check-Key": HEADER_SECRET,
            "X-Check-Literal": "literal",
        }})
    for skill in ("check-skill", "plugin-skill"):
        found = "ok" if skill in skills else "not seen"
        login_needed = run.name in LOGIN_SKILLS and not run.login
        results[f"skill {skill}"] = LOGIN_NEEDED if login_needed else found
    results.update(run.extra)
    results["settings after detach"] = detach(run)
    leaked = [str(p) for p in run.root.rglob("pwned")]
    results["no value ran as shell text"] = f"FAIL {leaked}" if leaked else "ok"
    return results


def check(name, binary, options):
    run = Run(name, binary, options)
    try:
        version = run.call("--version").strip().splitlines()
        skills = HARNESSES[name](run)
        return version[-1] if version else "?", verify(run, skills)
    finally:
        run.stop_leftovers()
        run.http.shutdown()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--attach", required=True, help="the built example attach_library")
    parser.add_argument("--work", required=True, help="new directory for homes, logs and output")
    parser.add_argument("--path", default="", help="directory of node, if needed")
    parser.add_argument("--login", action="append", default=[], choices=LOGIN_VARIABLES,
                        help="give this harness its key from the environment, and ask a model")
    parser.add_argument("harness", nargs="+", metavar="NAME=BINARY", help=", ".join(HARNESSES))
    options = parser.parse_args()
    options.attach = shutil.which(options.attach) or parser.error("--attach is not executable")
    options.work = str(pathlib.Path(options.work).absolute())
    chosen = dict(item.split("=", 1) for item in options.harness)
    unknown = chosen.keys() - HARNESSES.keys()
    if unknown:
        parser.error(f"unknown: {', '.join(unknown)}")
    for name in options.login:
        if name not in chosen:
            parser.error(f"--login {name} needs {name}=BINARY")
        if not os.environ.get(LOGIN_VARIABLES[name]):
            parser.error(f"--login {name} needs {LOGIN_VARIABLES[name]} in the environment")
    pathlib.Path(options.work).mkdir(mode=0o700)
    with concurrent.futures.ThreadPoolExecutor() as pool:
        runs = {name: pool.submit(check, name, path, options) for name, path in chosen.items()}
    failed = False
    for name, run in runs.items():
        version, results = run.result()
        print(f"{name} ({version})")
        for point, result in results.items():
            failed |= result not in ("ok", LOGIN_NEEDED)
            print(f"  {point}: {result}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

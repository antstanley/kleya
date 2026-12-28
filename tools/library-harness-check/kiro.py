"""What only Kiro CLI shows, and only after a login.

A session over the Agent Client Protocol (ACP) starts the servers and lists the skills before any
question is asked, so most points need no model. See README.md.
"""

import contextlib
import json
import os
import pathlib
import re
import select
import signal
import subprocess
import time

import server

SERVERS = ("check-stdio", "check-plugin", "/credential", "/literal", "/localhost")
NOT_LOGGED_IN = "You are not logged in"
START_SECONDS = 60
# How long nothing may happen before a point says that nothing happens.
QUIET_SECONDS = 10
MODEL_SECONDS = 180
SETTINGS = ".kiro/settings/mcp.json"
PERMISSIONS = ".kiro/settings/permissions.yaml"
TOOL_RULE = 'rules:\n  - capability: mcp\n    match: ["check-stdio/*"]\n    effect: allow\n'
SKILL_RULE = 'rules:\n  - capability: skill\n    match: ["*-skill"]\n    effect: allow\n'
# The user's file with a comment and a trailing comma.
COMMENTS = '{\n   // mine\n   "mcpServers": {},\n}\n'
# Real configuration that no run may change, below the home directory.
REAL = (".kiro/settings", ".kiro/skills", ".agents/skills")


class Session:
    """A session of one engine, which ends with the `with` block."""

    def __init__(self, run, name, home, *, env=None, agent=None):
        self.run = run
        self.home = home
        self.agent = agent
        self.engine = engine(run)
        self.messages = []
        self.buffer = b""
        self.count = 0
        self.log = run.root / f"acp-{name}.jsonl"
        self.first = len(run.records())  # Records before this one are of earlier sessions.
        env = run.env if env is None else env
        args = ["acp", "--agent-engine", self.engine]
        if agent and self.engine == "v2":
            args += ["--agent", agent]
        with (run.root / f"acp-{name}.txt").open("w") as errors:
            self.process = subprocess.Popen(
                [run.binary, *args],
                cwd=run.project,
                env={**env, "KIRO_HOME": str(home / ".kiro")},
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=errors,
                start_new_session=True,
            )

    def __enter__(self):
        client = {"name": "kleya-check", "version": "1"}
        self.call("initialize", {
            "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": client,
        })
        new = {"cwd": str(self.run.project), "mcpServers": []}
        if self.agent and self.engine == "v3":
            new["_meta"] = {"kiro": {"modeId": self.agent}}
        self.call("session/new", new)
        return self

    def __exit__(self, *_):
        self.process.stdin.close()
        try:
            self.process.wait(QUIET_SECONDS)
        except subprocess.TimeoutExpired:
            os.killpg(self.process.pid, signal.SIGKILL)
            self.process.wait()
        self.process.stdout.close()
        self.log.write_text("".join(json.dumps(message) + "\n" for message in self.messages))

    def call(self, method, params):
        self.count += 1
        request = {"jsonrpc": "2.0", "id": self.count, "method": method, "params": params}
        self.process.stdin.write(json.dumps(request).encode() + b"\n")
        self.process.stdin.flush()
        answered = self.until(lambda: any(
            m.get("id") == self.count and "method" not in m for m in self.messages
        ))
        if not answered or "error" in next(
            m for m in self.messages if m.get("id") == self.count and "method" not in m
        ):
            raise RuntimeError(f"Kiro did not accept {method}: see {self.log.name}")

    def until(self, done, seconds=START_SECONDS):
        """Read messages until `done` is true or the time is over, and return whether it is."""
        deadline = time.monotonic() + seconds
        while not done():
            if time.monotonic() > deadline:
                return False
            if not select.select([self.process.stdout], [], [], 0.2)[0]:
                continue
            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                return done()
            *lines, self.buffer = (self.buffer + chunk).split(b"\n")
            self.messages += [json.loads(line) for line in lines if line.strip()]
        return True

    def started(self):
        """What was recorded since this session began, by server."""
        found = {}
        for record in self.run.records()[self.first:]:
            found.setdefault(record["server"], []).append(record)
        return found

    def wait(self, *servers, seconds=START_SECONDS):
        return self.until(lambda: self.started().keys() >= set(servers), seconds)

    def last(self, method, *keys):
        """The value under `keys` in the last message of this kind, or an empty list."""
        for message in reversed(self.messages):
            if message.get("method") == method and keys[0] in message["params"]:
                value = message["params"]
                for key in keys:
                    value = value[key]
                return value
        return []

    def skills(self):
        """Name and, for V3, address of each skill that the session knows."""
        if self.engine == "v3":
            items = self.last("_kiro/progressive_context/items_changed", "items")
            return {i["name"]: i.get("uri", "") for i in items if i.get("type") == "skill"}
        prompts = self.last("_kiro.dev/commands/available", "prompts")
        return {p["name"]: "" for p in prompts if p.get("serverName", "").startswith("skill:")}

    def tools(self):
        """`server/tool` for each tool of an MCP server that a model is offered."""
        if self.engine == "v3":
            tags = self.last("_kiro/tools/didChange", "tags")
            return {t["tag"].lstrip("@") for t in tags if t["source"] == "mcp"}
        tools = self.last("_kiro.dev/commands/available", "tools")
        prefix = "mcp:"
        return {
            f"{t['source'][len(prefix):]}/{t['name']}"
            for t in tools if t["source"].startswith(prefix)
        }


def engine(run):
    return "v2" if run.name == "kiro-v2" else "v3"


def listed(run):
    """Whether Kiro reads the file. `mcp list global` lists only the servers of user agents."""
    text = run.call("mcp", "list")
    names = ("check-stdio", "check-http", "check-literal", "check-localhost", "check-plugin")
    missing = [name for name in names if name not in text]
    if missing and NOT_LOGGED_IN in text:
        return None
    return f"not seen: {', '.join(missing)}" if missing else "ok"


def expect(condition, reason):
    return "ok" if condition else f"FAIL {reason}"


def settle(session):
    """Give the session time for what should not happen."""
    session.until(lambda: False, QUIET_SECONDS)


def free_points(run):
    """Every point that needs a login and no model."""
    points = {}
    points.update(main_session(run))
    points["without the credentials"] = without_credentials(run)
    points["mcp.json with comments"] = with_comments(run)
    points["first start with only Kleya's files"] = only_kleya(run)
    points.update(custom_agents(run))
    return points


def main_session(run):
    """Servers, skills, tools, and a change while the session runs."""
    points = {}
    with Session(run, "main", run.home) as session:
        session.wait(*SERVERS)
        both = {"/literal", "/localhost"} <= session.started().keys()
        points["http://127.0.0.1 and localhost"] = "ok" if both else "not seen"
        session.until(lambda: len(session.tools()) >= 6, QUIET_SECONDS)
        settle(session)
        skills = session.skills()
        run.compared = len(run.records())  # Later records come from other settings.
        run.skills = [name for name in ("check-skill", "plugin-skill") if name in skills]
        if engine(run) == "v3":
            place = f"file://{run.home}/.kiro/skills/"
            wrong = [name for name in run.skills if not skills[name].startswith(place)]
            points["skills come from ~/.kiro/skills"] = expect(run.skills and not wrong, skills)
        points["skills of ~/.agents/skills"] = shared_skills(run, skills)
        points["tools of one name"] = same_name(run, session.tools())
        points["change in a running session"] = change(run, session)
    run.attach(run.home, run.state, "library")
    return points


def shared_skills(run, skills):
    """V3 also reads the real ~/.agents/skills, V2 does not. Only the names are compared."""
    directory = pathlib.Path.home() / ".agents/skills"
    theirs = {path.parent.name for path in directory.glob("*/SKILL.md")}
    if not theirs:
        return "not checked, this user has none"
    if engine(run) == "v3":
        return "ok" if theirs & skills.keys() else "not seen"
    return expect(not theirs & skills.keys(), "V2 read them")


def same_name(run, tools):
    """Each server has a tool `hello`. V3 offers all of them, V2 only one."""
    count = sum(tool.endswith("/hello") for tool in tools)
    wanted = len(SERVERS) if engine(run) == "v3" else 1
    return expect(count == wanted, f"{count} in place of {wanted}: {sorted(tools)}")


def change(run, session):
    """Attach a Library with one more server. Its second credential is not in the session."""
    run.write_library("library-late", late=True)
    run.attach(run.home, run.state, "library-late")
    if not session.wait("check-late", seconds=START_SECONDS):
        return "not seen"
    env = session.started()["check-late"][0]["env"]
    return expect(env == {"CHECK_TOKEN": run.secret}, env)


def without_credentials(run):
    env = {k: v for k, v in run.env.items() if not k.startswith("KLEYA_MCP_")}
    with Session(run, "no-credentials", run.home, env=env) as session:
        if not session.wait("check-stdio", "/credential"):
            return "not seen"
        started = session.started()
    stdio = started["check-stdio"][0]["env"]
    headers = started["/credential"][0]["headers"]
    text = "${KLEYA_MCP_CHECK_HTTP__AUTHORIZATION}"
    right = "CHECK_TOKEN" not in stdio and headers.get("Authorization") == text
    return expect(right, json.dumps([stdio, headers]))


def with_comments(run):
    """V3 reads such a file. V2 and `kiro-cli mcp` ignore all of it."""
    home = run.second_home("comments", {SETTINGS: COMMENTS})
    with Session(run, "comments", home) as session:
        if engine(run) == "v3":
            result = "ok" if session.wait(*SERVERS) else "not seen"
        else:
            settle(session)
            result = expect(not session.started(), "V2 read it, so correct docs/library.md")
    run.attach(home, run.root / "comments-state")
    return result if (home / SETTINGS).read_text() == COMMENTS else "FAIL the file has changed"


def only_kleya(run):
    home = run.second_home("first", {})
    with Session(run, "first", home) as session:
        if not session.wait(*SERVERS):
            return "not seen"
        session.until(lambda: session.skills(), QUIET_SECONDS)
        return "ok" if "check-skill" in session.skills() else "not seen: skills"


def custom_agents(run):
    """What the files of the user's own agents decide. Each has a server that must start."""
    own = {"command": run.python, "args": [server.__file__, str(run.log), "own"]}
    agents = {
        "check-include": {"tools": ["read", "@check-stdio"], "includeMcpJson": True},
        "check-all": {"tools": ["*"], "includeMcpJson": False},
        "check-neither": {"tools": ["read"]},
    }
    base = {"description": "check", "prompt": "Answer briefly.", "mcpServers": {"own": own}}
    home = run.second_home("agents", {
        f".kiro/agents/{name}.json": json.dumps({"name": name, **base, **agent})
        for name, agent in agents.items()
    })

    def look(agent):
        """Which servers of the Library started, and which tools and skills the agent has."""
        with Session(run, agent, home, agent=agent) as session:
            if not session.wait("own"):
                return None, set(), set()
            settle(session)
            servers = session.started().keys() & set(SERVERS)
            return servers, session.tools(), session.skills().keys()

    servers, tools, skills = look("check-include")
    included = servers == set(SERVERS) and any(t.startswith("check-stdio/") for t in tools)
    points = {"agent with includeMcpJson": expect(included, f"{servers} {tools}")}
    servers, _, _ = look("check-all")
    wanted = set(SERVERS) if engine(run) == "v3" else set()  # V3 needs only `*`.
    points["agent with all tools, without includeMcpJson"] = expect(servers == wanted, servers)
    servers, _, few = look("check-neither")
    points["agent without either"] = expect(servers == set(), servers)
    named = {"check-skill", "plugin-skill"} <= skills & few
    points["an agent knows the skills without resources"] = "ok" if named else "not seen"
    return points


class Chat:
    """Questions to a model in runs without a terminal."""

    def __init__(self, run):
        self.run = run

    def ask(self, question, *options):
        """How often the tool of `check-stdio` ran, and the output."""
        def calls():
            return sum(r["server"] == "check-stdio, call" for r in self.run.records())

        before = calls()
        question += " If a call is denied, stop at once and say so."
        text = self.run.call(
            "chat", f"--{engine(self.run)}", "--no-interactive", "--require-mcp-startup",
            "--model", self.run.model, *options, question, timeout=MODEL_SECONDS,
        )
        self.run.questions += 1
        # Only V3 shows them.
        self.run.credits += sum(float(c) for c in re.findall(r"Credits: ([0-9.]+)", text))
        return calls() - before, text

    def skills(self, *options):
        """Which skills the model has read, and whether a call was denied."""
        words = self.run.words
        _, text = self.ask(f"Load the skills {' and '.join(words)}, and answer only with "
                           "the word that each names.", *options)
        return [name for name, word in words.items() if word in text.lower()], "[denied]" in text

    def tool(self, *options):
        """Whether the tool ran and its answer arrived, and whether the call was denied."""
        tool = server.tool_name("check-stdio")
        called, text = self.ask(f"Call the tool {tool} once and answer only with the word that "
                                "it gives. Use no other tool.", *options)
        return bool(called and server.WORD in text.lower()), "[denied]" in text and tool in text


@contextlib.contextmanager
def user_file(run, path, text):
    """A file of the user, only for this block."""
    file = run.home / path
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text)
    try:
        yield
    finally:
        file.unlink()


def refused(result):
    """The outcome of a call that must be denied. A model that did not try it proves nothing."""
    done, denied = result
    if done:
        return "FAIL it ran"
    return "ok" if denied else "not seen: a call that was denied"


def model_points(run):
    """Five questions to a model: skills and a tool, without and with an approval."""
    chat = Chat(run)
    points = {"skills without an approval": refused(chat.skills())}
    if engine(run) == "v3":
        with user_file(run, PERMISSIONS, SKILL_RULE):
            read, _ = chat.skills()
    else:
        # V2 reads the file of a skill with its tool `read`, which this agent may use only there.
        places = {"read": {"allowedPaths": [f"{run.home}/.kiro/skills"]}}
        agent = {"name": "check-skills", "description": "check", "prompt": "Answer briefly.",
                 "tools": ["read"], "toolsSettings": places}
        with user_file(run, ".kiro/agents/check-skills.json", json.dumps(agent)):
            read, _ = chat.skills("--agent", "check-skills")
    run.skills = run.skills or read
    lacking = run.words.keys() - read
    points["skills with an approval"] = f"not seen: {sorted(lacking)}" if lacking else "ok"
    points["tool without an approval"] = refused(chat.tool())
    done, _ = chat.tool("--trust-tools=@check-stdio")
    points["tool with --trust-tools=@check-stdio"] = "ok" if done else "not seen"
    with user_file(run, PERMISSIONS, TOOL_RULE):
        result = chat.tool()
    if engine(run) == "v3":
        points["tool with permissions.yaml"] = "ok" if result[0] else "not seen"
    else:
        points["V2 ignores permissions.yaml"] = refused(result)
    return points

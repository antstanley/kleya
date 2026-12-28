"""What only Kiro CLI shows, and only after a login.

A session over the Agent Client Protocol (ACP) starts the servers and lists the skills before any
question is asked, so most points need no model. See README.md.
"""

import collections
import contextlib
import json
import os
import pathlib
import re
import select
import signal
import subprocess
import sys
import time

import server

SERVERS = ("check-stdio", "check-plugin", "/credential", "/literal", "/localhost")
NOT_LOGGED_IN = "You are not logged in"
START_SECONDS = 60
# How long nothing may happen before a point says that nothing happens.
QUIET_SECONDS = 10
MODEL_SECONDS = 180
QUESTIONS = 5  # How many `model_points` asks.
SETTINGS = ".kiro/settings/mcp.json"
OPTIONS = ".kiro/settings/cli.json"
PERMISSIONS = ".kiro/settings/permissions.yaml"
TOOL_RULE = 'rules:\n  - capability: mcp\n    match: ["check-stdio/*"]\n    effect: allow\n'
SKILL_RULE = 'rules:\n  - capability: skill\n    match: ["*-skill"]\n    effect: allow\n'
# The user's file with a comment and a trailing comma.
COMMENTS = '{\n   // mine\n   "mcpServers": {},\n}\n'
# Real configuration that no run may change, below the home directory.
REAL = (".kiro/settings", ".kiro/skills", ".kiro/agents", ".agents/skills")
# The state that Kiro keeps beside its login, below the home directory.
DATA = "Library/Application Support/kiro-cli" if sys.platform == "darwin" \
    else ".local/share/kiro-cli"
SKILLS = ("check-skill", "plugin-skill")
SKILLS_AGENT = "check-skills"
# Agents of the user, each with a server of its own that must start.
AGENTS = {
    "check-include": {"tools": ["read", "@check-stdio"], "includeMcpJson": True},
    "check-all": {"tools": ["*"], "includeMcpJson": False},
    "check-neither": {"tools": ["read"]},
}
# What the harness did with a request: whether it ran, the right answer came, and it was denied.
Answer = collections.namedtuple("Answer", "ran right denied")


def knowledge_bases():
    """The directories that V2 makes beside the login for each agent of the check."""
    place = pathlib.Path.home() / DATA / "knowledge_bases"
    return {path for name in (*AGENTS, SKILLS_AGENT) for path in place.glob(f"{name}_*")}


def remove_empty(paths):
    """Remove these directories. One that has a file in it stays."""
    for path in paths:
        for directory in (path / "models", path):
            with contextlib.suppress(OSError):
                directory.rmdir()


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
            env = {**env, "KIRO_HOME": str(home / ".kiro")}
            self.process = run.start(*args, env=env, stdin=subprocess.PIPE, stderr=errors)

    def __enter__(self):
        try:
            self.open()
        except BaseException:
            self.__exit__()
            raise
        return self

    def open(self):
        client = {"name": "kleya-check", "version": "1"}
        self.call("initialize", {
            "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": client,
        })
        new = {"cwd": str(self.run.project), "mcpServers": []}
        if self.agent and self.engine == "v3":
            new["_meta"] = {"kiro": {"modeId": self.agent}}
        self.call("session/new", new)

    def __exit__(self, *_):
        with contextlib.suppress(BrokenPipeError):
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


def free_points(run, points):
    """Every point that needs a login and no model. One that breaks does not hide the others."""
    def one(name, check):
        def add(run, points):
            points[name] = check(run)
        return name, add

    for name, check in (
        ("session", main_session),
        one("without the credentials", without_credentials),
        one("mcp.json with comments", with_comments),
        one("first start with only Kleya's files", only_kleya),
        ("custom agents", custom_agents),
    ):
        try:
            check(run, points)
        except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
            points[name] = f"FAIL {error}"


def main_session(run, points):
    """Servers, skills, tools, and a change while the session runs."""
    with Session(run, "main", run.home) as session:
        session.wait(*SERVERS)
        both = {"/literal", "/localhost"} <= session.started().keys()
        points["http://127.0.0.1 and localhost"] = "ok" if both else "not seen"
        settle(session)
        skills = session.skills()
        run.compared = len(run.records())  # Later records come from other settings.
        run.skills = [name for name in SKILLS if name in skills]
        if engine(run) == "v3":
            place = f"file://{run.home}/.kiro/skills/"
            found = {name: skills.get(name, "not seen") for name in SKILLS}
            right = all(address.startswith(place) for address in found.values())
            points["skills come from ~/.kiro/skills"] = expect(right, found)
        points["skills of ~/.agents/skills"] = shared_skills(run, skills)
        points["tools of one name"] = same_name(run, session.tools())
        points["change in a running session"] = change(run, session)
    run.attach(run.home, run.state, "library")


def shared_skills(run, skills):
    """V3 also reads the real ~/.agents/skills, V2 does not. Only the names are compared."""
    directory = pathlib.Path.home() / ".agents/skills"
    theirs = {path.parent.name for path in directory.glob("*/SKILL.md")}
    if not theirs:
        return "not checked, this user has none"
    if engine(run) == "v3":
        return "ok" if theirs & skills.keys() else "not seen"
    if not run.skills:
        return "not seen: any skill"
    return expect(not theirs & skills.keys(), "V2 read them")


def same_name(run, tools):
    """Each server has a tool `hello`. V3 offers all of them, V2 only one."""
    lacking = {server.tool_name(name) for name in SERVERS} - {t.split("/")[-1] for t in tools}
    if lacking:
        return f"not seen: {sorted(lacking)}"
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
            if not all(name in session.skills() for name in SKILLS):
                result = "not seen: the skills, so the session proves nothing"
    run.attach(home, run.root / "comments-state")
    return result if (home / SETTINGS).read_text() == COMMENTS else "FAIL the file has changed"


def only_kleya(run):
    home = run.second_home("first", {})
    with Session(run, "first", home) as session:
        if not session.wait(*SERVERS):
            return "not seen"
        known = session.until(lambda: session.skills().keys() >= set(SKILLS), QUIET_SECONDS)
        return "ok" if known else "not seen: skills"


def custom_agents(run, points):
    """What the files of the user's own agents decide."""
    own = {"command": run.python, "args": [server.__file__, str(run.log), "own"]}
    base = {"description": "check", "prompt": "Answer briefly.", "mcpServers": {"own": own}}
    home = run.second_home("agents", {
        f".kiro/agents/{name}.json": json.dumps({"name": name, **base, **agent})
        for name, agent in AGENTS.items()
    })

    def look(agent):
        """Which servers of the Library started, and which tools and skills the agent has."""
        with Session(run, agent, home, agent=agent) as session:
            if not session.wait("own"):
                return "its own server did not start", set(), set()
            settle(session)
            servers = session.started().keys() & set(SERVERS)
            return servers, session.tools(), session.skills().keys()

    servers, tools, skills = look("check-include")
    included = servers == set(SERVERS) and any(t.startswith("check-stdio/") for t in tools)
    points["agent with includeMcpJson"] = expect(included, f"{servers} {tools}")
    servers, _, _ = look("check-all")
    wanted = set(SERVERS) if engine(run) == "v3" else set()  # V3 needs only `*`.
    points["agent with all tools, without includeMcpJson"] = expect(servers == wanted, servers)
    servers, _, few = look("check-neither")
    points["agent without either"] = expect(servers == set(), servers)
    named = set(SKILLS) <= skills & few
    points["an agent knows the skills without resources"] = "ok" if named else "not seen"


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
        """Which skills the model has read, and the answer."""
        words = self.run.words
        _, text = self.ask(f"Load the skills {' and '.join(words)}, and answer only with "
                           "the word that each names.", *options)
        read = [name for name, word in words.items() if word in text.lower()]
        return read, Answer(bool(read), len(read) == len(words), "[denied]" in text)

    def tool(self, *options):
        tool = server.tool_name("check-stdio")
        called, text = self.ask(f"Call the tool {tool} once and answer only with the word that "
                                "it gives. Use no other tool.", *options)
        right = bool(called and server.WORD in text.lower())
        return Answer(bool(called), right, "[denied]" in text and tool in text)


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


def refused(answer):
    """The outcome of a call that must be denied. A model that did not try it proves nothing."""
    if answer.ran:
        return "FAIL it ran"
    return "ok" if answer.denied else "not seen: a call that was denied"


def model_points(run, points):
    """Questions to a model: skills and a tool, without and with an approval."""
    chat = Chat(run)
    points["skills without an approval"] = refused(chat.skills()[1])
    if engine(run) == "v3":
        with user_file(run, PERMISSIONS, SKILL_RULE):
            read, _ = chat.skills()
    else:
        # V2 reads the file of a skill with its tool `read`, which this agent may use only there.
        places = {"read": {"allowedPaths": [f"{run.home}/.kiro/skills"]}}
        agent = {"name": SKILLS_AGENT, "description": "check", "prompt": "Answer briefly.",
                 "tools": ["read"], "toolsSettings": places}
        with user_file(run, f".kiro/agents/{SKILLS_AGENT}.json", json.dumps(agent)):
            read, _ = chat.skills("--agent", SKILLS_AGENT)
    run.skills = run.skills or read
    lacking = run.words.keys() - read
    points["skills with an approval"] = f"not seen: {sorted(lacking)}" if lacking else "ok"
    points["tool without an approval"] = refused(chat.tool())
    answer = chat.tool("--trust-tools=@check-stdio")
    points["tool with --trust-tools=@check-stdio"] = "ok" if answer.right else "not seen"
    with user_file(run, PERMISSIONS, TOOL_RULE):
        answer = chat.tool()
    if engine(run) == "v3":
        points["tool with permissions.yaml"] = "ok" if answer.right else "not seen"
    else:
        points["V2 ignores permissions.yaml"] = refused(answer)

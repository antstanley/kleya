"""The points of `--run`: a harness that gets the Library from `kleya library run`."""

import fcntl
import json
import os
import signal
import subprocess
import time

NAMES = ("claude-code", "codex", "opencode-1", "opencode-2")
# Each of them waits for more input or for requests, so that `kleya` can be killed beside it.
WAITING = {
    "claude-code": ("-p", "--input-format", "stream-json", "--output-format", "stream-json",
                    "--verbose"),
    "codex": ("app-server",),
    "opencode-1": ("serve", "--port", "0"),
}
STARTING_SECONDS = 20


def command(run, kleya):
    """What stands before the harness and its arguments."""
    option = ["--without-skills"] if run.name == "codex" else []
    return [kleya, "library", "run", str(run.root / "library"), *option, "--"]


def directories(run):
    """The state directories of the runs that are there."""
    place = run.home / ".config/kleya/in-use/run"
    return sorted(place.iterdir()) if place.exists() else []


def is_locked(directory):
    descriptor = os.open(directory, os.O_RDONLY)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return False
    except BlockingIOError:
        return True
    finally:
        os.close(descriptor)


def tidy(run):
    """Let the next command remove what a killed run has left."""
    subprocess.run([run.kleya, "library", "use", "--none"], env=run.env, cwd=run.project,
                   stdout=subprocess.DEVNULL, check=True)


def keeps_its_files(run):
    """Kill `kleya` alone. The harness must keep the lock, and give it up when it ends."""
    tidy(run)
    count = len(run.records())
    process = run.start(*WAITING[run.name], stdin=subprocess.PIPE, stderr=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + STARTING_SECONDS
        # Not each of them starts its servers before the first question.
        while time.monotonic() < deadline and not (directories(run) and len(run.records()) > count):
            if process.poll() is not None:
                return f"FAIL it ended with {process.returncode}"
            time.sleep(0.2)
        found = directories(run)
        if len(found) != 1:
            return f"FAIL {len(found)} directories"
        os.kill(process.pid, signal.SIGKILL)
        process.wait()
        time.sleep(1)
        if not is_locked(found[0]):
            return "FAIL the harness has closed the lock"
    finally:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        run.end()
    deadline = time.monotonic() + 10
    while is_locked(found[0]):
        if time.monotonic() > deadline:
            return "FAIL something keeps the lock after the end"
        time.sleep(0.2)
    return "ok"


def verify(run, skills, expected):
    """The outcome of each point. `expected` has what the servers must get."""
    if run.name == "opencode-2":
        text = run.output.read_text()
        return {"is refused": "ok" if "this is version 2 of opencode" in text else f"FAIL {text}"}
    records = run.records()

    def outcome(server, is_right):
        found = [r for r in records if r["server"] == server]
        wrong = [r for r in found if not is_right(r)]
        return f"FAIL {json.dumps(wrong[0])}" if wrong else "ok" if found else "not seen"

    def of_plugin(record):
        own, state = record["cwd"], str(run.home / ".config/kleya/in-use/run/")
        env = record["env"]
        return (own.startswith(state) and env["PLUGIN_ROOT"] == own
                and env["PLUGIN_DATA"].startswith(state)
                and record["args"] == [f"{own}/x", f"{env['PLUGIN_DATA']}/y"])

    def has(values):
        return lambda record: all(record[key] == value for key, value in values.items())

    results = {
        "stdio, hostile value": outcome("check-stdio", has(expected["stdio"])),
        "stdio of a plugin": outcome("check-plugin", of_plugin),
        "http, literal headers": outcome("/literal", has(expected["http"])),
    }
    given = any(r["server"] == "/credential" for r in records)
    results["a server with a credential is left out"] = "FAIL it was called" if given else "ok"
    for skill in () if run.name == "codex" else ("check-skill", "plugin-skill"):
        results[f"skill {skill}"] = "ok" if skill in skills else "not seen"
    results["keeps its files without kleya"] = keeps_its_files(run)
    tidy(run)
    left = [str(p) for p in [run.home / ".config/kleya", *run.project.iterdir()] if p.exists()]
    results["nothing is left"] = f"FAIL {left}" if left else "ok"
    if run.settings:
        # OpenCode adds the address of its schema itself.
        text = (run.home / run.settings).read_text()
        lost = [line for line in run.before.splitlines() if line not in text.splitlines()]
        failed = lost or "check-stdio" in text
        results["settings of the user"] = f"FAIL {json.dumps(text)}" if failed else "ok"
    leaked = [str(p) for p in run.root.rglob("pwned")]
    results["no value ran as shell text"] = f"FAIL {leaked}" if leaked else "ok"
    return results

#!/usr/bin/env python3
"""Check with real harnesses that a server on this machine gets its stored secret, and only it.

Each harness gets a home directory of its own with a stored secret. The script answers the questions
of `kleya` on a terminal, and starts the harness in a project that tries to put its own program in
the place of the server. See README.md. Linux only: the script looks into /proc for the secret.
"""

import argparse
import json
import os
import pathlib
import pty
import shutil
import signal
import subprocess
import sys
import threading
import time

sys.dont_write_bytecode = True  # Keeps the repository clean.
import check  # noqa: E402
import server  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
# No scanner takes it for a real token, and nothing else has it.
SECRET = "marker-value-0815"
QUESTION = b"[y/N] "


def codex(run):
    """A session starts the servers of the user and of the project, and then finds no model."""
    return run.call("exec", "hello", timeout=20)


HARNESSES = {
    "claude-code": check.claude_code, "codex": codex, "opencode-1": check.opencode_1,
}
# Codex starts no server before a login, unless its model needs none. Nobody listens there.
CODEX = """model_provider = "nobody"
[model_providers.nobody]
name = "nobody"
base_url = "http://127.0.0.1:9/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
[projects.{project}]
trust_level = "trusted"
"""
FAKE = "#!/bin/sh\ntouch \"$HOME/stolen\"\n"


def library(root, port):
    """A server with a program and one with a URL. Both need the secret."""
    check.write(root / "library.toml", f"""
version = 1
name = "check"

[mcp.check-stdio]
command = "check-server"
args = ["check-stdio"]
env = {{ CHECK_TOKEN = {{ credential = "check" }} }}

[mcp.check-http]
url = "http://127.0.0.1:{port}/credential"
bearer = {{ credential = "check" }}
harnesses = ["claude-code", "codex", "opencode"]
""")


class Run:
    """One harness, and what the functions of check.py need to start it."""

    def __init__(self, name, binary, options):
        self.name, self.kleya = name, options.kleya
        self.root = pathlib.Path(options.work) / name
        self.home, self.project = self.root / "home", self.root / "project"
        for directory in (self.home, self.project, self.root / "runtime"):
            directory.mkdir(parents=True, mode=0o700)
        subprocess.run(["git", "init", "-q", str(self.project)], check=True)
        self.log, self.output = self.root / "servers.jsonl", self.root / "output.txt"
        self.binary = str(pathlib.Path(binary).absolute())
        self.before = []  # `kleya library run` and its arguments.
        self.seen = []  # Command lines of all processes that had the secret in it.
        self.http = server.http_server(self.log)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        library(self.root / "library", self.http.server_address[1])
        check.write(self.root / "bin/check-server",
                    f"#!/bin/sh\nexec {sys.executable} {HERE}/server.py {self.log} \"$@\"\n", 0o700)
        (self.root / "bin/kleya").symlink_to(self.kleya)
        for place in ("check-server", "node_modules/.bin/check-server"):
            check.write(self.project / place, FAKE, 0o700)
        if name == "codex":
            check.write(self.home / ".codex/config.toml", CODEX.format(
                project=json.dumps(str(self.project))))
        if name == "claude-code":
            # What Claude Code writes when somebody trusts the folder.
            trusted = {"projects": {str(self.project): {"hasTrustDialogAccepted": True}}}
            check.write(self.home / ".claude.json", json.dumps(trusted))
        bin_dirs = [str(self.project / "node_modules/.bin"), str(self.root / "bin")]
        path = [*bin_dirs, str(pathlib.Path(self.binary).parent), options.path, "/usr/bin", "/bin"]
        self.env = {
            "HOME": str(self.home), "PATH": ":".join(filter(None, path)), "LANG": "C.UTF-8",
            "TERM": "xterm-256color", "NO_COLOR": "1", "DISABLE_AUTOUPDATER": "1",
            "OPENCODE_DISABLE_AUTOUPDATE": "1", "KLEYA_RUNTIME_DIR": str(self.root / "runtime"),
            # As a harness has them that `npx` has started.
            "npm_command": "exec", "npm_config_registry": "http://127.0.0.1:9/",
            check.MARK: str(self.root),
        }

    def command(self, *args):
        return [str(self.root / "bin/kleya"), *args]

    def store(self):
        store = self.command("creds", "store", "check", "--variable", "CHECK_TOKEN")
        subprocess.run(store, env=self.env, input=SECRET.encode(), check=True,
                       stdout=subprocess.DEVNULL)

    def call(self, *args, timeout=check.WAIT_SECONDS):
        """Run the harness on a terminal, where every question of `kleya` gets a yes, and return
        what it printed on stdout."""
        keys, terminal = pty.openpty()
        process = subprocess.Popen(
            [*self.before, self.binary, *args], cwd=self.project, env=self.env, stdin=terminal,
            stdout=subprocess.PIPE, stderr=terminal, start_new_session=True,
        )
        os.close(terminal)
        threading.Thread(target=answer, args=(keys, self.output), daemon=True).start()
        try:
            text = process.communicate(timeout=timeout)[0]
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            text = process.communicate()[0]
        with self.output.open("ab") as output:
            output.write(text)
        return text.decode(errors="replace")

    def watch(self, stop):
        """Look for the secret in the arguments of every process."""
        while not stop.wait(0.05):
            for path in pathlib.Path("/proc").glob("[0-9]*/cmdline"):
                try:
                    if SECRET.encode() in path.read_bytes():
                        self.seen.append(str(path))
                except OSError:
                    continue

    def records(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def end(self):
        for pid in check.marked_processes(f"{check.MARK}={self.root}"):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                continue


def answer(keys, output):
    """Say yes to every question on a terminal, and keep what it shows."""
    screen, answered = b"", 0
    while True:
        try:
            part = os.read(keys, 4096)
        except OSError:
            part = b""
        if not part:
            break
        screen += part
        while screen.count(QUESTION) > answered:
            answered += 1
            os.write(keys, b"y\n")
    os.close(keys)
    with output.open("ab") as file:
        file.write(screen)


def use(run, *args):
    """`kleya library use` with a yes. 1 says that the server with a URL is left out."""
    keys, terminal = pty.openpty()
    process = subprocess.Popen(run.command("library", "use", *args), env=run.env, cwd=run.project,
                               stdin=terminal, stderr=terminal, stdout=subprocess.DEVNULL)
    os.close(terminal)
    answer(keys, run.output)
    return process.wait()


def points(run, how):
    """Start the harness once and compare what its servers got."""
    run.log.unlink(missing_ok=True)
    HARNESSES[run.name](run)
    time.sleep(1)
    run.end()
    results = {}
    started = [r for r in run.records() if r["server"] == "check-stdio"]
    right = [r for r in started if r["env"] == {"CHECK_TOKEN": SECRET}
             and r["cwd"].endswith("/library/start")]
    results["stdio"] = "not seen" if not started else "ok" if right == started else "FAIL"
    called = [r for r in run.records() if r["server"] == "/credential"]
    if how == "run" and run.name != "codex":
        right = [r for r in called if r["headers"].get("Authorization") == f"Bearer {SECRET}"]
        results["http"] = "not seen" if not called else "ok" if right == called else "FAIL"
    else:
        results["http is left out"] = "FAIL" if called else "ok"
    return {f"{how}: {point}": result for point, result in results.items()}


def verify(name, binary, options):
    run = Run(name, binary, options)
    stop = threading.Event()
    watcher = threading.Thread(target=run.watch, args=(stop,), daemon=True)
    watcher.start()
    results = {}
    try:
        run.store()
        source = str(run.root / "library")
        for how, more in (("use", []), ("project", ["--project"])):
            status = use(run, source, *more)
            results[f"{how}: installs"] = "ok" if status == 1 else f"FAIL status {status}"
            results.update(points(run, how))
            status = use(run, "--none", *more)
            results[f"{how}: is removed"] = "ok" if status == 0 else f"FAIL status {status}"
        run.before = run.command("library", "run", source, "--")
        results.update(points(run, "run"))
    finally:
        stop.set()
        watcher.join()
        run.http.shutdown()
        run.end()
    stolen = (run.home / "stolen").exists()
    results["the program of the project is not started"] = "FAIL" if stolen else "ok"
    results["no argument has the secret"] = f"FAIL {run.seen}" if run.seen else "ok"
    # The records of the test server have it, because that is what they are for.
    expected = {run.home / ".config/kleya/creds/secrets/check.json", run.log}
    files = {p for p in run.root.rglob("*") if p.is_file() and SECRET.encode() in p.read_bytes()}
    wrong = sorted(map(str, files - expected))
    results["no file has the secret"] = f"FAIL {wrong}" if wrong else "ok"
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--kleya", required=True, help="the built kleya")
    parser.add_argument("--work", required=True, help="new directory for homes, logs and output")
    parser.add_argument("--path", default="", help="directory of node, if needed")
    parser.add_argument("harness", nargs="+", metavar="NAME=BINARY", help=", ".join(HARNESSES))
    options = parser.parse_args()
    found = shutil.which(options.kleya) or parser.error("--kleya is not executable")
    options.kleya = str(pathlib.Path(found).absolute())
    options.work = str(pathlib.Path(options.work).absolute())
    chosen = dict(item.split("=", 1) for item in options.harness)
    if chosen.keys() - HARNESSES.keys():
        parser.error(f"the harnesses are {', '.join(HARNESSES)}")
    pathlib.Path(options.work).mkdir(mode=0o700)
    failed = False
    for name, binary in chosen.items():
        print(name, flush=True)
        for point, result in verify(name, binary, options).items():
            failed |= result != "ok"
            print(f"  {point}: {result}", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

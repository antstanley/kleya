#!/usr/bin/python3 -I
"""Login-user session helper. Never print input, even on failure."""
import base64
import json
import os
from pathlib import Path
import re
import socket
import stat
import sys
import tempfile
import time

ROOT = Path.home() / ".kleya-session"
FILE = ROOT / "environment.json"


def private(path, mode):
    info = path.lstat()
    if info.st_uid != os.getuid() or info.st_mode != mode:
        raise ValueError()


def cleanup():
    try:
        private(ROOT, stat.S_IFDIR | 0o700)
        private(FILE, stat.S_IFREG | 0o600)
        FILE.unlink()
    except FileNotFoundError:
        pass


def validate(data):
    if data["expires"] <= time.time() or not data["values"]:
        raise ValueError()
    return data["values"]


def store(data):
    validate(data)
    ROOT.mkdir(mode=0o700, exist_ok=True)
    cleanup()
    with tempfile.NamedTemporaryFile(dir=ROOT, delete=False) as tmp:
        try:
            tmp.write(json.dumps(data).encode())
            tmp.close()
            private(Path(tmp.name), stat.S_IFREG | 0o600)
            os.replace(tmp.name, FILE)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def shell(values):
    os.environ.pop("SSH_AUTH_SOCK", None)
    os.environ.update(values)
    login = os.environ["SHELL"]
    os.execv(login, ["-" + os.path.basename(login)])


def open_session(mode, session=None):
    if mode not in ("env-only", "env-file"):
        raise ValueError()
    packet = json.loads(base64.b64decode(os.environ.pop("KLEYA_SESSION"), validate=True))
    if mode == "env-file":
        private(ROOT, stat.S_IFDIR | 0o700)
        private(FILE, stat.S_IFREG | 0o600)
        saved = json.loads(FILE.read_bytes())
        if packet != saved["generation"]:
            raise ValueError()
        packet = saved
    values = validate(packet)
    agent = os.environ.pop("SSH_AUTH_SOCK", None)
    if packet["git"]:
        if not agent:
            raise ValueError()
        values["SSH_AUTH_SOCK"] = agent
    if not session:
        shell(values)
    if not re.fullmatch("[a-z0-9_-]{1,63}", session):
        raise ValueError()
    # Keep values out of the tmux server's global environment and command line.
    # Only a newly created initial shell consumes the one-shot socket.
    directory = tempfile.mkdtemp(prefix="kleya-", dir="/tmp")
    address = directory + "/session"
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(address)
    listener.listen(1)
    listener.settimeout(10)
    if os.fork() == 0:
        try:
            with listener.accept()[0] as peer:
                peer.sendall(json.dumps(values).encode())
        finally:
            os.unlink(address)
            os.rmdir(directory)
        os._exit(0)
    listener.close()
    os.execvp("tmux", ["tmux", "new-session", "-A", "-s", session,
                       "/usr/local/bin/kleya-session", "consume", address])


def main(action, *args):
    os.umask(0o077)
    if action == "capability":
        if os.environ.get("KLEYA_SESSION") != "probe":
            sys.exit(2)
        print("kleya-session-v1 env-only env-file")
    elif action == "clean":
        cleanup()
    elif action == "install":
        store(json.load(sys.stdin))
    elif action == "open":
        open_session(*args)
    elif action == "consume":
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(args[0])
            values = json.load(peer.makefile())
        shell(values)
    else:
        sys.exit(2)


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except Exception:
        sys.exit(74)

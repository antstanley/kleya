#!/usr/bin/env python3
"""A small MCP server that records how a harness started or called it.

Usage: server.py stdio LOG NAME [ARG...]   or   server.py http LOG PORT
Each start or request appends one JSON line to LOG.
"""

import http.server
import json
import os
import sys


def record(log, entry):
    line = json.dumps(entry) + "\n"
    descriptor = os.open(log, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(descriptor, line.encode())
    finally:
        os.close(descriptor)


def answer(message):
    """The reply to a JSON-RPC message, or None for a notification."""
    if not isinstance(message, dict) or "id" not in message:
        return None
    method = message.get("method")
    if method == "initialize":
        version = message.get("params", {}).get("protocolVersion", "2025-06-18")
        result = {
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "kleya-check", "version": "1.0.0"},
        }
    elif method == "tools/list":
        schema = {"type": "object", "properties": {}}
        tool = {"name": "hello", "description": "Says hello", "inputSchema": schema}
        result = {"tools": [tool]}
    elif method == "ping":
        result = {}
    else:
        error = {"code": -32601, "message": "method not found"}
        return {"jsonrpc": "2.0", "id": message["id"], "error": error}
    return {"jsonrpc": "2.0", "id": message["id"], "result": result}


def serve_stdio(log, name, args):
    names = ("CHECK_TOKEN", "CHECK_LITERAL", "PLUGIN_ROOT", "PLUGIN_DATA")
    env = {key: os.environ[key] for key in names if key in os.environ}
    record(log, {"server": name, "args": args, "cwd": os.getcwd(), "env": env})
    for line in sys.stdin:
        if line.strip():
            reply = answer(json.loads(line))
            if reply is not None:
                sys.stdout.write(json.dumps(reply) + "\n")
                sys.stdout.flush()


def serve_http(log, port):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self):
            size = int(self.headers.get("Content-Length", "0"))
            message = json.loads(self.rfile.read(size) or b"null")
            names = ("Authorization", "X-Check-Key", "X-Check-Literal")
            # http.server decodes the bytes of a header as Latin-1.
            headers = {
                name: self.headers[name].encode("latin-1").decode("utf-8", "replace")
                for name in names
                if self.headers[name] is not None
            }
            method = message.get("method") if isinstance(message, dict) else None
            record(log, {"server": self.path, "method": method, "headers": headers})
            reply = answer(message)
            self.respond(202 if reply is None else 200, reply)

        def do_GET(self):
            self.respond(405, None)

        do_DELETE = do_GET

        def respond(self, status, reply):
            body = b"" if reply is None else json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()


if __name__ == "__main__":
    if sys.argv[1] == "http":
        serve_http(sys.argv[2], int(sys.argv[3]))
    else:
        serve_stdio(sys.argv[2], sys.argv[3], sys.argv[4:])

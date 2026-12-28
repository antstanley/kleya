#!/usr/bin/env python3
"""A small MCP server that records how a harness started or called it.

Usage: server.py LOG NAME [ARG...]
Each start appends one JSON line to LOG. check.py runs the HTTP server in its own process.
"""

import http.server
import json
import os
import sys

# Only an answer of the tool has it, so a harness that knows it has called the tool.
WORD = "saffron"
# Recorded, whatever case a client sends them in.
LITERAL_HEADERS = ("X-Check-Literal", "X-Check-Name", "X-Check-Command")


def record(log, entry):
    line = json.dumps(entry) + "\n"
    descriptor = os.open(log, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(descriptor, line.encode())
    finally:
        os.close(descriptor)


def tool_name(server):
    """The tool that only this server has. Every server also has one with the name `hello`."""
    return "word_of_" + server.strip("/").replace("-", "_")


def answer(message, server):
    """The reply of a server to a JSON-RPC message, or None for a notification."""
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
        names = {"hello": "Says hello", tool_name(server): "Gives the word of this server"}
        tools = [{"name": n, "description": d, "inputSchema": schema} for n, d in names.items()]
        result = {"tools": tools}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": f"The word of this server is {WORD}."}]}
    elif method == "ping":
        result = {}
    else:
        error = {"code": -32601, "message": "method not found"}
        return {"jsonrpc": "2.0", "id": message["id"], "error": error}
    return {"jsonrpc": "2.0", "id": message["id"], "result": result}


def serve_stdio(log, name, args):
    names = ("CHECK_TOKEN", "CHECK_LATER", "PLUGIN_ROOT", "PLUGIN_DATA")
    env = {
        key: value
        for key, value in os.environ.items()
        if key in names or key.startswith("CHECK_LITERAL")
    }
    record(log, {"server": name, "args": args, "cwd": os.getcwd(), "env": env})
    for line in sys.stdin:
        if line.strip():
            message = json.loads(line)
            if isinstance(message, dict) and message.get("method") == "tools/call":
                record(log, {"server": f"{name}, call"})
            reply = answer(message, name)
            if reply is not None:
                sys.stdout.write(json.dumps(reply) + "\n")
                sys.stdout.flush()


def http_server(log):
    """A server on a free port of the loopback interface, which is not yet serving."""

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self):
            size = int(self.headers.get("Content-Length", "0"))
            message = json.loads(self.rfile.read(size) or b"null")
            names = ("Authorization", "X-Check-Key", *LITERAL_HEADERS)
            # http.server decodes the bytes of a header as Latin-1.
            headers = {
                name: self.headers[name].encode("latin-1").decode("utf-8", "replace")
                for name in names
                if self.headers[name] is not None
            }
            method = message.get("method") if isinstance(message, dict) else None
            record(log, {"server": self.path, "method": method, "headers": headers})
            reply = answer(message, self.path)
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

    return http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)


if __name__ == "__main__":
    serve_stdio(sys.argv[1], sys.argv[2], sys.argv[3:])

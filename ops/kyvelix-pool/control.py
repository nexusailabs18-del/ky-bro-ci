#!/usr/bin/env python3
"""Tiny control endpoint so the always-on VPS can check and revive the pool.

The sandbox has no cron and nothing inside it restarts itself, so the VPS polls
this. It exposes exactly two things and nothing else:

    GET  /status    -> pool state, no token needed (read-only, no secrets)
    POST /bootstrap -> runs bootstrap.sh, requires the token

The token lives in `control_token` next to this file. The endpoint deliberately
cannot run arbitrary commands: bootstrap.sh is a fixed script that only starts
the supervisor if it is missing.
"""
import json
import os
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
TOKEN_PATH = os.path.join(HERE, "control_token")
PORT = int(os.environ.get("POOL_CONTROL_PORT", "12000"))


def token():
    try:
        return open(TOKEN_PATH).read().strip()
    except OSError:
        return ""


def pool_status():
    try:
        r = subprocess.run([sys.executable, os.path.join(HERE, "coord.py"), "status"],
                           capture_output=True, text=True, timeout=90)
        running = subprocess.run(["pgrep", "-fc", "python3 supervise.py"],
                                 capture_output=True, text=True).stdout.strip()
        return {"ok": True, "supervisors": int(running or 0),
                "board": (r.stdout or "").strip().splitlines()[-1:],
                "status": (r.stdout or "").strip().splitlines()}
    except Exception as e:
        return {"ok": False, "error": repr(e)}


class Handler(BaseHTTPRequestHandler):
    def _send(self, code, payload):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.rstrip("/") in ("/status", ""):
            return self._send(200, pool_status())
        return self._send(404, {"error": "not found"})

    def do_POST(self):
        if self.path.rstrip("/") != "/bootstrap":
            return self._send(404, {"error": "not found"})
        supplied = self.headers.get("X-Pool-Token", "")
        expected = token()
        if not expected or supplied != expected:
            return self._send(403, {"error": "bad token"})
        r = subprocess.run([os.path.join(HERE, "bootstrap.sh")],
                           capture_output=True, text=True, timeout=300)
        return self._send(200, {"rc": r.returncode,
                                "stdout": (r.stdout or "")[-2000:],
                                "stderr": (r.stderr or "")[-500:]})

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (self.address_string(), fmt % args))


if __name__ == "__main__":
    if not token():
        print("control_token missing; refusing to start an unauthenticated endpoint")
        sys.exit(1)
    ThreadingHTTPServer(("0.0.0.0", PORT), Handler).serve_forever()

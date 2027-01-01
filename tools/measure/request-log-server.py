#!/usr/bin/env python3
"""Static file server that records every request it answers as JSONL.

Usage:
  python3 request-log-server.py --dir DIR --port PORT --log FILE.jsonl

One line per request:
  {"t": <monotonic seconds>, "method": "...", "path": "...", "status": 200,
   "bytes": 1234, "ctype": "text/html; charset=utf-8", "dest": "<Sec-Fetch-Dest>"}

`dest` is the browser-supplied Sec-Fetch-Dest, which distinguishes the document
load (`document`), stylesheets (`style`), images (`image`), fonts (`font`) and
media (`video`/`audio`/`track`) without guessing from the path.
"""
import argparse, json, os, time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

LOG = None
T0 = time.monotonic()


class Handler(SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _serve(self, head_only):
        path = self.path.split("?")[0]
        fs_path = self.translate_path(path)
        if os.path.isdir(fs_path):
            fs_path = os.path.join(fs_path, "index.html")
        status, nbytes, ctype = 404, 0, ""
        if os.path.isfile(fs_path):
            try:
                with open(fs_path, "rb") as f:
                    body = f.read()
            except OSError:
                body = None
            if body is not None:
                status, nbytes = 200, len(body)
                ctype = self.guess_type(fs_path)
        if LOG:
            with open(LOG, "a") as f:
                f.write(json.dumps({
                    "t": round(time.monotonic() - T0, 4),
                    "method": self.command,
                    "path": path,
                    "status": status,
                    "bytes": nbytes,
                    "ctype": ctype,
                    "dest": self.headers.get("Sec-Fetch-Dest", ""),
                    "ua_dest": self.headers.get("Sec-Fetch-Mode", ""),
                }) + "\n")
        if status != 200:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(nbytes))
        self.end_headers()
        if not head_only:
            self.wfile.write(body)

    def do_GET(self):
        self._serve(False)

    def do_HEAD(self):
        self._serve(True)


def main():
    global LOG
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--log", required=True)
    ap.add_argument("--bind", default="127.0.0.1")
    a = ap.parse_args()
    LOG = a.log
    open(LOG, "w").close()
    os.chdir(a.dir)
    srv = ThreadingHTTPServer((a.bind, a.port), Handler)
    print(f"serving {a.dir} on http://{a.bind}:{a.port} -> {a.log}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()

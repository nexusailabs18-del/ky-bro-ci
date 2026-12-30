#!/usr/bin/env python3
"""Static server for the deterministic CSS visibility-plan fixture corpus.

Serves the directory this file lives in on **two ports** so the four
`KYVELIX_VIS*` cases can be reproduced with no internet:

    primary  127.0.0.1:18080   -> the page under test (same-origin docs)
    alt      0.0.0.0:18081     -> the "other origin" sheet

Why two *hosts* and not just two ports
--------------------------------------
`vis_same_org` -> `jsrt::selector::script_party` classifies a sheet by host /
registrable domain and **ignores the port** (`host_of` strips `:port`).  So
`127.0.0.1:18080` and `127.0.0.1:18081` are the SAME operator and a sheet on
the second port is treated as same-org, not foreign.  To exercise the real
"foreign sheet is never fetched" path, `cross-origin.html` points its only
sheet at a *different loopback host* on the second port:

    http://127.0.0.2:18081/foreign.css

`127.0.0.2` is on the loopback /8 (no DNS, no /etc/hosts edit needed on Linux).
The alt port binds `0.0.0.0`, so it answers on both `127.0.0.1:18081`
(same-org asset-CDN shape) and `127.0.0.2:18081` (foreign shape).

Stdlib only.  Usage:

    python3 serve.py                       # 127.0.0.1:18080 + 0.0.0.0:18081
    python3 serve.py --primary-port 8080 --alt-port 8081
    python3 serve.py --primary-host 0.0.0.0
"""

from __future__ import annotations

import argparse
import functools
import sys
import threading
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

DEFAULT_PRIMARY_HOST = "127.0.0.1"
DEFAULT_PRIMARY_PORT = 18080
DEFAULT_ALT_HOST = "0.0.0.0"
DEFAULT_ALT_PORT = 18081
DEFAULT_SHEET_DELAY_MS = 0

# Sheets whose answer is delayed by `--sheet-delay-ms`. These are the two
# "slow" sheets the measured baselines need: slow-sheet.css (shape B, the
# escalating shell) and tier0-hides.css (shape A, tier-0 answers + a hiding
# rule). With the default 0 every response is unchanged.
DELAYED_SHEETS = frozenset({"slow-sheet.css", "tier0-hides.css"})


class VisHandler(SimpleHTTPRequestHandler):
    """SimpleHTTPRequestHandler with a one-line access log and an optional
    artificial delay on the "slow" sheets (so the stylesheet-fetch cost is
    reproducible offline)."""

    def __init__(self, *args, directory: str | None = None, sheet_delay_s: float = 0.0, **kwargs):
        self._sheet_delay_s = sheet_delay_s
        super().__init__(*args, directory=directory, **kwargs)

    def log_message(self, fmt: str, *args) -> None:  # noqa: A003 - stdlib name
        sys.stderr.write("[vis-fixtures] %s %s\n" % (self.address_string(), fmt % args))

    def _delay_for_path(self) -> float:
        if self._sheet_delay_s <= 0:
            return 0.0
        name = self.path.split("?", 1)[0].rstrip("/").rsplit("/", 1)[-1]
        return self._sheet_delay_s if name in DELAYED_SHEETS else 0.0

    def send_head(self):  # noqa: D401 - stdlib override
        delay = self._delay_for_path()
        if delay > 0:
            time.sleep(delay)
        return super().send_head()


def _make_server(host: str, port: int, directory: str, sheet_delay_s: float) -> ThreadingHTTPServer:
    handler = functools.partial(VisHandler, directory=directory, sheet_delay_s=sheet_delay_s)
    httpd = ThreadingHTTPServer((host, port), handler)
    httpd.daemon_threads = True
    return httpd


def _serve(server: ThreadingHTTPServer) -> None:
    try:
        server.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


def _banner(primary: str, alt: str) -> str:
    return f"""
vis-fixtures corpus is live (Ctrl-C to stop)

  primary : http://{primary}/
  alt     : http://{alt}/   (also reachable at http://127.0.0.2:{alt.rsplit(':', 1)[1]}/)

Cases (see README.md):
  same-origin  http://{primary}/same-origin.html
  tier0-heavy  http://{primary}/tier0-heavy.html
  cross-origin http://{primary}/cross-origin.html     (foreign sheet on the alt host)
  over-cap     http://{primary}/over-cap.html
  tier0-hides  http://{primary}/tier0-hides.html      (shape A: tier-0 answers, sheet hides a block)
  escalating   http://{primary}/escalating-shell.html (shape B: tier-0 fails, page escalates)

`--sheet-delay-ms N` sleeps N ms before answering slow-sheet.css / tier0-hides.css
(default 0 = no delay, current behaviour) so the stylesheet-fetch cost is
reproducible offline:

  curl -o /dev/null -w '%{{time_total}}\\n' http://{primary}/slow-sheet.css

Point a shipped engine at one page, e.g.:
  KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \\
    kyvelix scrape http://{primary}/same-origin.html

Reminder: `KYVELIX_VIS_FETCH_CSS` is OFF by default and an EMPTY value reads as
ON; to force it off use `env -u KYVELIX_VIS_FETCH_CSS ...`.  Pages are padded
above the 16 KiB fastpath floor (`KYVELIX_NATIVE_FASTPATH_MIN`, default 16384)
so the external-fetch phase is eligible; below that floor the skip is
`small-doc`.
"""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Two-port static server for the vis-fixtures corpus.")
    parser.add_argument("--primary-host", default=DEFAULT_PRIMARY_HOST,
                        help=f"primary bind host (default {DEFAULT_PRIMARY_HOST})")
    parser.add_argument("--primary-port", type=int, default=DEFAULT_PRIMARY_PORT,
                        help=f"primary port (default {DEFAULT_PRIMARY_PORT})")
    parser.add_argument("--alt-host", default=DEFAULT_ALT_HOST,
                        help=f"alt bind host (default {DEFAULT_ALT_HOST})")
    parser.add_argument("--alt-port", type=int, default=DEFAULT_ALT_PORT,
                        help=f"alt port (default {DEFAULT_ALT_PORT})")
    parser.add_argument("--dir", default=".",
                        help="directory to serve (default: this script's directory)")
    parser.add_argument("--sheet-delay-ms", type=float, default=float(DEFAULT_SHEET_DELAY_MS),
                        help="sleep this many ms before answering slow-sheet.css / "
                             f"tier0-hides.css (default {DEFAULT_SHEET_DELAY_MS} = no delay)")
    args = parser.parse_args(argv)

    if args.primary_port == args.alt_port:
        parser.error("--primary-port and --alt-port must differ")
    if args.sheet_delay_ms < 0:
        parser.error("--sheet-delay-ms must be >= 0")

    import os

    directory = os.path.abspath(args.dir)
    if not os.path.isdir(directory):
        parser.error(f"--dir is not a directory: {directory}")

    sheet_delay_s = args.sheet_delay_ms / 1000.0

    try:
        primary_srv = _make_server(args.primary_host, args.primary_port, directory, sheet_delay_s)
    except OSError as exc:
        sys.stderr.write(f"cannot bind primary {args.primary_host}:{args.primary_port}: {exc}\n")
        return 2
    try:
        alt_srv = _make_server(args.alt_host, args.alt_port, directory, sheet_delay_s)
    except OSError as exc:
        primary_srv.server_close()
        sys.stderr.write(f"cannot bind alt {args.alt_host}:{args.alt_port}: {exc}\n")
        return 2

    primary = f"{args.primary_host}:{args.primary_port}"
    alt = f"{args.alt_host}:{args.alt_port}"
    sys.stderr.write(_banner(primary, alt))

    primary_thread = threading.Thread(target=_serve, args=(primary_srv,), daemon=True)
    primary_thread.start()
    try:
        _serve(alt_srv)
    except KeyboardInterrupt:
        pass
    finally:
        primary_srv.shutdown()
        primary_thread.join(timeout=2)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

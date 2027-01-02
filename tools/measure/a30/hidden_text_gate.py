#!/usr/bin/env python3
"""A30 — regression gate: CSS-hidden text must never appear in scrape output.

Loads each of the 8 hidden-text fixtures, runs the *scrape path* of a shipped
engine on it, and asserts per fixture that

  * every token inside a `display:none` / `visibility:hidden` element is ABSENT
    from the extracted text (`no-hidden:<page>:<token>`), and
  * the fixture's visible control token IS present
    (`visible:<page>:<token>`, so an empty or failed scrape cannot pass silently).

Modes:
  clean   the product path (`KYVELIX_EXTRACTION_MODE=1`, visibility plan on) — must pass.
  leak    the visibility plan is switched off (`KYVELIX_VIS_CSS=0`); the same
          assertions MUST fail — proof the gate has teeth. A shipped binary
          cannot "delete a vis-reapply call" without a rebuild, so the leak is
          injected through the knob that disables the plan.
  derive  print the hidden/visible table derived from the fixtures and exit.

Exit 0 = gate passed (clean) / gate went red as required (leak).
Exit 1 = gate failed (clean) / gate stayed green (leak). Exit 2 = setup error.
Stdlib only.
"""
import argparse
import json
import pathlib
import re
import socket
import subprocess
import sys
import tempfile
import time
from html.parser import HTMLParser

REPO = pathlib.Path(__file__).resolve().parents[3]
FIXTURE_DIRS = [REPO / "tools" / "vis-fixtures", REPO / "tools" / "measure" / "a27"]

# page -> visible control tokens (the positive side of each fixture) and any
# per-page env the fixture needs to be a *fair* test (over-cap hides via five
# sheets, so its arm must raise the cap or three tokens leak by design).
FIXTURES = {
    "hidden-mechs.html": {"visible": ["VISIBLE_CONTROL_SENTINEL", "VISIBLE_TAIL_SENTINEL"], "env": {}},
    "hidden-mechs-all.html": {"visible": ["VISIBLE_TOKEN_CONTROL"], "env": {}},
    "hidden-mechs-extra.html": {"visible": ["VISIBLE_TOKEN_CONTROL"], "env": {}},
    "tier0-hides.html": {"visible": ["TIER0HIDES_VISIBLE_TOKEN"], "env": {}},
    "same-origin.html": {"visible": ["VISIBLE_TOKEN_ALPHA", "VISIBLE_TOKEN_GAMMA"], "env": {}},
    "over-cap.html": {"visible": ["OVERCAP_VISIBLE_TOKEN_ZETA"], "env": {"KYVELIX_VIS_CSS_MAX": "5"}},
    "hidden-negative-control.html": {"visible": ["A27_VISIBLE_CONTROL"], "env": {}},
    "hidden-inline-only.html": {"visible": ["A27_VISIBLE_CONTROL"], "env": {}},
}

TOKEN = re.compile(r"\b[A-Z][A-Z0-9_]{4,}\b")
HIDE_DECL = re.compile(r"(?<![-\w])(display\s*:\s*none|visibility\s*:\s*hidden)", re.I)
RULE = re.compile(r"([^{}]+)\{([^{}]*)\}", re.S)
VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link",
        "meta", "param", "source", "track", "wbr"}


class HiddenText(HTMLParser):
    """Collects tokens whose enclosing element (or an ancestor) is CSS-hidden."""

    def __init__(self, classes, ids):
        super().__init__(convert_charrefs=True)
        self.classes = classes
        self.ids = ids
        self.stack = []          # one entry per open element: reason or None
        self.found = []          # (token, reason)

    def _reason(self, tag, attrs):
        d = dict(attrs)
        if HIDE_DECL.search(d.get("style") or ""):
            return "inline-style"
        if any(c in self.classes for c in (d.get("class") or "").split()):
            return "sheet-class"
        if (d.get("id") or "") in self.ids:
            return "sheet-id"
        return None

    def handle_starttag(self, tag, attrs):
        if tag in VOID:
            return
        self.stack.append(self._reason(tag, attrs))

    def handle_endtag(self, tag):
        if tag in VOID:
            return
        if self.stack:
            self.stack.pop()

    def handle_data(self, data):
        if any(self.stack):
            why = next(r for r in reversed(self.stack) if r)
            for tok in TOKEN.findall(data):
                self.found.append((tok, why))


def attr(attrs, name):
    m = re.search(name + r'\s*=\s*"([^"]*)"', attrs, re.I)
    return m.group(1) if m else ""


def page_path(page):
    for d in FIXTURE_DIRS:
        p = d / page
        if p.exists():
            return p
    raise SystemExit(f"SETUP: fixture {page} not found in {FIXTURE_DIRS}")


def hidden_selectors(html, base):
    """Class/id selectors hidden by a stylesheet or a <style> block on this page."""
    sheets = re.findall(r"<style[^>]*>(.*?)</style>", html, re.S | re.I)
    for href in re.findall(r'<link[^>]*href="([^"]+\.css)"', html, re.I):
        f = base / href
        if f.exists():
            sheets.append(f.read_text(errors="replace"))
    classes, ids = set(), set()
    for css in sheets:
        css = re.sub(r"/\*.*?\*/", "", css, flags=re.S)
        for sel, body in RULE.findall(css):
            if not HIDE_DECL.search(body):
                continue
            for part in sel.split(","):
                part = part.strip()
                if not part:
                    continue
                last = part.split()[-1].split(":")[0]
                if last.startswith("."):
                    classes.add(last[1:])
                elif last.startswith("#"):
                    ids.add(last[1:])
    return classes, ids


def derive(page):
    """(token, mechanism) for every token inside a CSS-hidden element of `page`."""
    p = page_path(page)
    html = p.read_text(errors="replace")
    classes, ids = hidden_selectors(html, p.parent)
    parser = HiddenText(classes, ids)
    parser.feed(html)
    return parser.found


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def scrape(engine, url, extra_env):
    env = {"PATH": "/usr/bin:/bin:/usr/local/bin", "HOME": "/tmp",
           "KYVELIX_EXTRACTION_MODE": "1"}
    env.update(extra_env)
    out = subprocess.run(
        [str(engine), "scrape", url, "--port-base", str(free_port()),
         "--timeout-ms", "25000", "--retries", "0"],
        capture_output=True, text=True, env=env, timeout=180)
    rec = None
    for line in out.stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            d = json.loads(line)
        except Exception:
            continue
        if "text_len" in d and "url" in d:
            rec = d
    return rec, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--artifact", default="/workspace/subagents/artifact-pin5")
    ap.add_argument("--engine", default=None, help="binary path (overrides --artifact)")
    ap.add_argument("--mode", choices=("clean", "leak", "derive"), default="clean")
    a = ap.parse_args()

    table = {page: derive(page) for page in FIXTURES}
    if a.mode == "derive":
        for page, hid in table.items():
            toks = sorted({t for t, _ in hid})
            print(f"{page}: {len(toks)} hidden token(s)")
            for tok, why in sorted(set(hid)):
                print(f"    {tok:34s} {why}")
        return 0

    engine = pathlib.Path(a.engine) if a.engine else pathlib.Path(a.artifact) / "kyvelix"
    if not engine.exists():
        print(f"SETUP: no engine at {engine}", file=sys.stderr)
        return 2

    root = pathlib.Path(tempfile.mkdtemp(prefix="a30-"))
    for d in FIXTURE_DIRS:
        for f in d.iterdir():
            if f.is_file() and f.suffix in (".html", ".css"):
                (root / f.name).write_bytes(f.read_bytes())

    port = free_port()
    srv = subprocess.Popen([sys.executable, "-m", "http.server", str(port),
                            "--bind", "127.0.0.1"], cwd=root,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), 0.2).close()
                break
            except OSError:
                time.sleep(0.1)
        # The sheet-driven fixtures need the fetch on (A27's clean arm does the
        # same); inline-style hiding applies regardless.
        extra = {"KYVELIX_VIS_FETCH_CSS": "1"}
        if a.mode == "leak":
            extra["KYVELIX_VIS_CSS"] = "0"
        failures = 0
        checked = 0
        for page, spec in FIXTURES.items():
            env = dict(extra)
            env.update(spec["env"])
            rec, raw = scrape(engine, f"http://127.0.0.1:{port}/{page}", env)
            if rec is None:
                print(f"FAIL setup:{page}: no record (rc={raw.returncode})")
                failures += 1
                continue
            text = rec.get("text") or ""
            page_fail = 0
            for tok, why in table[page]:
                checked += 1
                if tok in text:
                    print(f"FAIL no-hidden:{page}:{tok} leaked ({why}) "
                          f"[engine={rec.get('engine')} text_len={rec.get('text_len')}]")
                    page_fail += 1
            for tok in spec["visible"]:
                checked += 1
                if tok not in text:
                    print(f"FAIL visible:{page}:{tok} missing "
                          f"[stop_reason={rec.get('stop_reason')} text_len={rec.get('text_len')}]")
                    page_fail += 1
            failures += page_fail
            print(f"{'FAIL' if page_fail else 'ok  '} {page:32s} "
                  f"hidden={len({t for t, _ in table[page]})} text_len={rec.get('text_len')} "
                  f"engine={rec.get('engine')}")
        print(f"\nmode={a.mode} fixtures={len(FIXTURES)} assertions={checked} failures={failures}")
        if a.mode == "leak":
            print("A30 LEAK MODE: gate is red as required" if failures
                  else "A30 LEAK MODE: gate stayed GREEN — the assertions have no teeth")
            return 0 if failures else 1
        print("A30 GATE PASSED" if not failures else "A30 GATE FAILED")
        return 0 if not failures else 1
    finally:
        srv.terminate()


if __name__ == "__main__":
    sys.exit(main())

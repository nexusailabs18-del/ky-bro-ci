#!/usr/bin/env python3
"""A27 — negative control: a scrape must not contain hidden text.

Serves hidden-negative-control.html over loopback, drives the shipped engine
through tools/measure/cdp_scrape.mjs, and asserts that the extracted text
contains zero hidden tokens while the visible control token survives.

    --mode clean : the product path (visibility plan on) must drop every hidden token.
    --mode leak  : the plan is switched off (KYVELIX_VIS_CSS=0, fetch still on);
                   the same assertions MUST fail — proof the test has teeth.
    --mode default: the engine's out-of-the-box env (no visibility switches).

Exit 0 = all assertions passed. Exit 1 = a named assertion failed. Exit 2 = setup error.
"""
import argparse, json, os, socket, subprocess, sys, time, pathlib, re

HERE = pathlib.Path(__file__).resolve().parent
DRIVER = HERE.parent / "cdp_scrape.mjs"
PAGE = "hidden-negative-control.html"

HIDDEN = {
    "A27-4": ("A27_HIDDEN_SHEET_CLASS", "display:none via the external sheet"),
    "A27-5": ("A27_HIDDEN_INLINE_SHEET", "display:none via the inline <style> block"),
    "A27-6": ("A27_HIDDEN_ATTR_DISPLAY", "display:none via an inline style attribute"),
    "A27-7": ("A27_HIDDEN_ATTR_VISIBILITY", "visibility:hidden via an inline style attribute"),
}
VISIBLE = "A27_VISIBLE_CONTROL"


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def wait_http(url, tries=120):
    for _ in range(tries):
        if subprocess.run(["curl", "-s", "-m", "1", "-o", "/dev/null", url]).returncode == 0:
            return True
        time.sleep(0.1)
    return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--artifact", default="/workspace/subagents/artifact-pin5")
    ap.add_argument("--mode", choices=("clean", "leak", "default"), default="clean")
    ap.add_argument("--out", default=str(HERE / "evidence"))
    ap.add_argument("--page", default=PAGE)
    a = ap.parse_args()
    out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True)
    engine = pathlib.Path(a.artifact) / "kyvelix"
    if not engine.exists():
        print(f"SETUP: no engine at {engine}", file=sys.stderr); return 2

    web_port, cdp_port = free_port(), free_port()
    web = subprocess.Popen([sys.executable, "-m", "http.server", str(web_port),
                            "--bind", "127.0.0.1"], cwd=HERE,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    env = {"PATH": "/usr/bin:/bin:/usr/local/bin", "HOME": "/tmp",
           "KYVELIX_EXTRACTION_MODE": "1", "KYVELIX_VIS_DEBUG": "1"}
    if a.mode in ("clean", "leak"):
        env["KYVELIX_VIS_FETCH_CSS"] = "1"
    if a.mode == "leak":
        env["KYVELIX_VIS_CSS"] = "0"
    log = open(out / f"engine-{a.mode}.log", "w")
    eng = subprocess.Popen([str(engine), f"--remote-debugging-port={cdp_port}"],
                           env=env, stdout=log, stderr=log)
    try:
        if not wait_http(f"http://127.0.0.1:{cdp_port}/json/version"):
            print("SETUP: engine never opened the CDP port", file=sys.stderr); return 2
        if not wait_http(f"http://127.0.0.1:{web_port}/{a.page}"):
            print("SETUP: fixture server never answered", file=sys.stderr); return 2
        url = f"http://127.0.0.1:{web_port}/{a.page}"
        res = subprocess.run(["node", str(DRIVER), str(cdp_port), url, "45000"],
                             capture_output=True, text=True, timeout=180)
        (out / f"driver-{a.mode}.json").write_text(res.stdout)
        drv = json.loads(res.stdout.strip().splitlines()[-1])
        text = ((drv.get("extract") or {}).get("text") or "")
        (out / f"text-{a.mode}.txt").write_text(text)
    finally:
        eng.terminate(); eng.wait(timeout=15); web.terminate(); web.wait(timeout=15); log.close()

    failures = []
    def check(name, ok, detail):
        print(f"{'PASS' if ok else 'FAIL'}  [{name}] {detail}")
        if not ok:
            failures.append(f"{name}: {detail}")

    check("A27-1", bool(drv.get("ok")), "Kyvelix.extract returned ok")
    check("A27-2", len(text) > 0, f"extracted text_len={len(text)}")
    check("A27-3", VISIBLE in text, f"visible control token {VISIBLE} present")
    src = (HERE / a.page).read_text()
    for name, (tok, why) in HIDDEN.items():
        if tok not in src:
            print(f"SKIP  [{name}] {tok} not present in {a.page}")
            continue
        n = len(re.findall(r"\b" + tok + r"\b", text))
        check(name, n == 0, f"{tok} occurrences={n} ({why})")

    print(f"\nmode={a.mode} artifact={engine} text_len={len(text)} "
          f"failures={len(failures)}")
    for f in failures:
        print(f"ASSERTION FAILED: {f}")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())

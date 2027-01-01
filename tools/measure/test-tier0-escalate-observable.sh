#!/usr/bin/env bash
# test-tier0-escalate-observable.sh — A15 integration test (no cargo).
#
# A4 asks: can an operator SEE that the visibility pass skipped a page for
# `tier0-escalate`? The fixture is `escalating-shell.html` (a thin SPA shell
# tier-0 cannot answer; L2/REPORT-drift). This test asserts the reason on every
# channel the product claims to expose:
#
#   A  engine stderr   `[WKA36] vis url=<page> ... skip=tier0-escalate`
#   B  product JSON    the `skip` field of a `kyvelix-scrape --json` run record
#   C  harness column  `skip_reason` in tools/measure/vis-fetch-report.sh's table
#
# Exit: 0 = all three agree; otherwise 10 | bitmask(A=1, B=2, C=4);
#       2 = usage / setup failure. Every failure names the field and the fix.
#
# Usage: test-tier0-escalate-observable.sh [--artifact DIR] [--scrape PATH]
#                                          [--page FILE] [--timeout-ms MS]
set -u

ART=/workspace/subagents/artifact-pin5
SCRAPE=""
PAGE=escalating-shell.html
TIMEOUT_MS=20000
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ART="${2:-}"; shift 2 ;;
    --scrape)   SCRAPE="${2:-}"; shift 2 ;;
    --page)     PAGE="${2:-}"; shift 2 ;;
    --timeout-ms) TIMEOUT_MS="${2:-}"; shift 2 ;;
    --help|-h) sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1 (--help)" >&2; exit 2 ;;
  esac
done
[ -x "$ART/kyvelix" ] || { echo "setup: no engine at $ART/kyvelix" >&2; exit 2; }
[ -n "$SCRAPE" ] || SCRAPE="$ART/kyvelix-scrape"
[ -x "$SCRAPE" ] || { echo "setup: no scrape binary at $SCRAPE (pass --scrape)" >&2; exit 2; }
command -v node >/dev/null || { echo "setup: node not found" >&2; exit 2; }

OUT="$(mktemp -d /tmp/a15-test.XXXXXX)"
PORTS="$(python3 - <<'PY'
import socket
def free():
    s=socket.socket(); s.bind(("127.0.0.1",0)); p=s.getsockname()[1]; s.close(); return p
print(free(), free())
PY
)"
set -- $PORTS
P1=$1; P2=$2
python3 "$REPO/tools/vis-fixtures/serve.py" --dir "$REPO/tools/vis-fixtures" \
  --primary-port "$P1" --alt-port "$P2" >"$OUT/serve.log" 2>&1 &
SRV=$!
trap 'kill $SRV 2>/dev/null; [ -n "${ENG:-}" ] && kill "$ENG" 2>/dev/null' EXIT
for _ in $(seq 1 50); do curl -sf -o /dev/null "http://127.0.0.1:$P1/$PAGE" && break; sleep 0.1; done
URL="http://127.0.0.1:$P1/$PAGE"
fail=0

# --- A: engine stderr -------------------------------------------------------
EP="$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')"
KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1 KYVELIX_VIS_FETCH_CSS=1 \
  "$ART/kyvelix" --remote-debugging-port="$EP" >"$OUT/engine.err" 2>&1 &
ENG=$!
for _ in $(seq 1 100); do curl -sf -o /dev/null "http://127.0.0.1:$EP/json/version" && break; sleep 0.1; done
node "$REPO/tools/measure/cdp_scrape.mjs" "$EP" "$URL" "$TIMEOUT_MS" \
  >"$OUT/extract.json" 2>"$OUT/node.err"
kill "$ENG" 2>/dev/null; wait "$ENG" 2>/dev/null; ENG=""
line="$(grep -o "\[WKA36\] vis url=$URL .*skip=[^ ]*" "$OUT/engine.err" | head -1)"
if printf '%s' "$line" | grep -q 'skip=tier0-escalate'; then
  echo "PASS A: engine stderr says skip=tier0-escalate"
else
  echo "FAIL A: no '[WKA36] ... skip=tier0-escalate' line for $URL in $OUT/engine.err"
  echo "        (got: '${line:-<no WKA36 line>}'); the engine must run with KYVELIX_VIS_DEBUG=1"
  echo "        and must contain the WKA163 gate (pin5 predates it)."
  fail=$((fail|1))
fi

# --- B: product JSON -------------------------------------------------------
KYVELIX_EXTRACTION_MODE=1 "$SCRAPE" --engine "$ART/kyvelix" --url "$URL" --runs 1 \
  --json "$OUT/scrape.json" >"$OUT/scrape.out" 2>&1
b="$(python3 - "$OUT/scrape.json" <<'PY'
import json,sys
try:
    d=json.load(open(sys.argv[1]))
except Exception as e:
    print("no-json: %s" % e); raise SystemExit
runs=d.get("runs") or []
if not runs:
    print("no-run-records"); raise SystemExit
r=runs[0]
if "skip" not in r:
    print("no-skip-field (run keys: %s)" % ",".join(sorted(r)[:6]) + ",...")
elif r["skip"]=="tier0-escalate":
    print("ok")
else:
    print("skip=%r" % (r["skip"],))
PY
)"
if [ "$b" = "ok" ]; then
  echo "PASS B: scrape JSON run record carries skip=\"tier0-escalate\""
else
  echo "FAIL B: scrape JSON has no usable skip: $b"
  echo "        fix: ScrapeResult.skip is already at crates/kyvelix/src/scrape/mod.rs:821"
  echo "        (= cap.vis_skip); the shipped scrape binary predates it — rebuild from HEAD."
  fail=$((fail|2))
fi

# --- C: harness column -----------------------------------------------------
bash "$REPO/tools/measure/vis-fetch-report.sh" --artifact "$ART" --base-url "http://127.0.0.1:$P1" \
  --out "$OUT/harness" "$PAGE" >"$OUT/harness.log" 2>&1
c="$(python3 - "$OUT/harness/report.tsv" <<'PY'
import csv,sys
try:
    rows=list(csv.DictReader(open(sys.argv[1]),delimiter="\t"))
except Exception as e:
    print("no-report: %s" % e); raise SystemExit
if not rows:
    print("empty-report"); raise SystemExit
if "skip_reason" not in rows[0]:
    print("no-skip_reason-column (columns: %s)" % ",".join(rows[0].keys())); raise SystemExit
vals={r["arm"]:r.get("skip_reason","") for r in rows}
print("ok" if any(v=="tier0-escalate" for v in vals.values()) else "values=%r" % vals)
PY
)"
if [ "$c" = "ok" ]; then
  echo "PASS C: harness skip_reason column prints tier0-escalate"
else
  echo "FAIL C: harness column check failed: $c"
  echo "        fix: add a skip_reason column to tools/measure/vis-fetch-report.sh, parsed from"
  echo "        the same [WKA36] line as sheets_fetched/fetch_ms (parse_row, ~line 210)."
  fail=$((fail|4))
fi

echo "----"
if [ "$fail" -eq 0 ]; then
  echo "RESULT: tier0-escalate is observable on A, B and C (artifacts: $OUT)"
  exit 0
fi
names=""; [ $((fail&1)) -ne 0 ] && names="$names A"; [ $((fail&2)) -ne 0 ] && names="$names B"; [ $((fail&4)) -ne 0 ] && names="$names C"
echo "RESULT: failed channel(s):$names (bitmask $fail); logs: $OUT"
exit $((10|fail))
